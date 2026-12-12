//! Firewall rules (FW-02, FW-03): validated specs, matching by a Nephos marker
//! in the comment, and the retry-safe ensure/delete steps shared by security
//! groups, VM firewalls and VNet firewalls.

use std::collections::BTreeMap;

use reqwest::Method;
use serde_json::Value;

use super::options::LogLevel;
use crate::client::PveClient;
use crate::error::{Error, Result};
use crate::guard::valid_name;
use crate::sdn::names::{self, Form, flag, scalar};

/// Prefix of the comment that identifies a rule as Nephos's.
const MARKER: &str = "nephos:";

/// Where a rule lives. Decides which types and fields are allowed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RuleScope {
    Group,
    Vm,
    Vnet,
}

/// Direction of a rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuleKind {
    /// Traffic into the VM or group's members.
    In,
    /// Traffic out of them.
    Out,
    /// Traffic forwarded across a VNet (VNet firewall only, FW-01).
    Forward,
    /// A reference to a security group (VM firewall only, FW-02).
    Group,
}

impl RuleKind {
    fn as_str(self) -> &'static str {
        match self {
            RuleKind::In => "in",
            RuleKind::Out => "out",
            RuleKind::Forward => "forward",
            RuleKind::Group => "group",
        }
    }
}

/// What a rule does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuleAction {
    /// Let it through.
    Accept,
    /// Drop silently.
    Drop,
    /// Drop and tell the sender.
    Reject,
    /// Apply this Nephos security group (needs [`RuleKind::Group`]).
    Group(String),
}

/// A rule to ensure. `id` names it: it is stored in the comment as
/// `nephos:<id>`, and that is how a retry finds the rule again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleSpec {
    /// Stable ID, usually derived from the rule's UUID (`[A-Za-z0-9_.-]`, at most 64).
    pub id: String,
    /// Readable text appended to the comment (printable ASCII, at most 150).
    pub note: Option<String>,
    /// Direction or group reference.
    pub kind: RuleKind,
    /// Action, or the group to apply.
    pub action: RuleAction,
    /// `tcp`, `udp`, `icmp`, `icmpv6` or a protocol number.
    pub proto: Option<String>,
    /// Source: comma list of `a.b.c.d`, `a.b.c.d/n`, `a.b.c.d-e.f.g.h` or `+<Nephos ip set>`.
    pub source: Option<String>,
    /// Destination, same syntax as `source`.
    pub dest: Option<String>,
    /// Source ports: comma list of `n` or `n:m`. Needs `tcp` or `udp`.
    pub sport: Option<String>,
    /// Destination ports, same syntax. Needs `tcp` or `udp`.
    pub dport: Option<String>,
    /// A Proxmox macro such as `SSH` or `Ping`.
    pub macro_name: Option<String>,
    /// NIC the rule applies to (`net0`); VM firewall only.
    pub iface: Option<String>,
    /// Logging for this rule.
    pub log: Option<LogLevel>,
    /// Whether the rule is active.
    pub enable: bool,
    /// Position for a new rule (0 = first). Default: Proxmox puts it first.
    pub pos: Option<u32>,
}

impl RuleSpec {
    /// An enabled rule with no match fields yet.
    pub fn new(id: impl Into<String>, kind: RuleKind, action: RuleAction) -> Self {
        RuleSpec {
            id: id.into(),
            note: None,
            kind,
            action,
            proto: None,
            source: None,
            dest: None,
            sport: None,
            dport: None,
            macro_name: None,
            iface: None,
            log: None,
            enable: true,
            pos: None,
        }
    }

    fn comment(&self) -> String {
        match &self.note {
            Some(n) => format!("{MARKER}{} {n}", self.id),
            None => format!("{MARKER}{}", self.id),
        }
    }

    pub(crate) fn validate(&self, scope: RuleScope) -> Result<()> {
        if !valid_name(&self.id) {
            return Err(Error::Config(format!("invalid rule ID `{}`", self.id)));
        }
        if let Some(n) = &self.note {
            names::text("rule note", n, 150)?;
        }
        let kind_ok = match scope {
            RuleScope::Group => matches!(self.kind, RuleKind::In | RuleKind::Out),
            RuleScope::Vm => !matches!(self.kind, RuleKind::Forward),
            RuleScope::Vnet => self.kind == RuleKind::Forward,
        };
        if !kind_ok {
            return Err(Error::Config(format!(
                "a `{}` rule is not allowed here",
                self.kind.as_str()
            )));
        }
        match (&self.kind, &self.action) {
            (RuleKind::Group, RuleAction::Group(g)) => names::owned_group(g)?,
            (RuleKind::Group, _) | (_, RuleAction::Group(_)) => {
                return Err(Error::Config(
                    "a group action needs a group rule, and the other way round".into(),
                ));
            }
            _ => {}
        }
        if self.kind == RuleKind::Group
            && [
                &self.proto,
                &self.source,
                &self.dest,
                &self.sport,
                &self.dport,
                &self.macro_name,
            ]
            .iter()
            .any(|f| f.is_some())
        {
            return Err(Error::Config("a group rule only takes an iface".into()));
        }
        if let Some(p) = &self.proto {
            proto(p)?;
        }
        for (what, v) in [("source", &self.source), ("dest", &self.dest)] {
            if let Some(v) = v {
                address_list(what, v)?;
            }
        }
        for (what, v) in [("sport", &self.sport), ("dport", &self.dport)] {
            if let Some(v) = v {
                if !matches!(self.proto.as_deref(), Some("tcp" | "udp")) {
                    return Err(Error::Config(format!("{what} needs proto tcp or udp")));
                }
                port_list(what, v)?;
            }
        }
        if let Some(m) = &self.macro_name {
            let ok = m.len() <= 32
                && m.starts_with(|c: char| c.is_ascii_uppercase())
                && m.chars().all(|c| c.is_ascii_alphanumeric());
            if !ok {
                return Err(Error::Config(format!("invalid macro `{m}`")));
            }
        }
        if let Some(i) = &self.iface {
            let ok = scope == RuleScope::Vm && iface(i);
            if !ok {
                return Err(Error::Config(format!("invalid iface `{i}`")));
            }
        }
        Ok(())
    }

    /// The request fields, fixed keys only. `pos` is added by the caller.
    fn render(&self) -> Vec<(&'static str, String)> {
        let mut f = Form::new();
        f.put("type", self.kind.as_str());
        f.put(
            "action",
            match &self.action {
                RuleAction::Accept => "ACCEPT",
                RuleAction::Drop => "DROP",
                RuleAction::Reject => "REJECT",
                RuleAction::Group(g) => g,
            },
        );
        f.put("comment", self.comment())
            .put("enable", flag(self.enable));
        f.put_opt("proto", self.proto.as_deref())
            .put_opt("source", self.source.as_deref())
            .put_opt("dest", self.dest.as_deref())
            .put_opt("sport", self.sport.as_deref())
            .put_opt("dport", self.dport.as_deref())
            .put_opt("macro", self.macro_name.as_deref())
            .put_opt("iface", self.iface.as_deref())
            .put_opt("log", self.log.map(LogLevel::as_str));
        f.as_slice().to_vec()
    }
}

/// `net0` to `net31`, no leading zeros.
fn iface(i: &str) -> bool {
    i.strip_prefix("net")
        .is_some_and(|n| n.parse::<u8>().is_ok_and(|v| v < 32 && v.to_string() == n))
}

fn proto(p: &str) -> Result<()> {
    let ok = matches!(p, "tcp" | "udp" | "icmp" | "icmpv6")
        || p.parse::<u8>().is_ok_and(|n| n.to_string() == p);
    if ok {
        Ok(())
    } else {
        Err(Error::Config(format!("invalid proto `{p}`")))
    }
}

fn port_list(what: &str, v: &str) -> Result<()> {
    let bad = || Error::Config(format!("invalid {what} `{v}`"));
    let port = |s: &str| {
        s.parse::<u16>()
            .ok()
            .filter(|p| *p >= 1 && p.to_string() == s)
    };
    for item in v.split(',') {
        match item.split_once(':') {
            Some((a, b)) => match (port(a), port(b)) {
                (Some(a), Some(b)) if a <= b => {}
                _ => return Err(bad()),
            },
            None => {
                port(item).ok_or_else(bad)?;
            }
        }
    }
    Ok(())
}

fn address_list(what: &str, v: &str) -> Result<()> {
    let bad = || Error::Config(format!("invalid {what} `{v}`"));
    for item in v.split(',') {
        if let Some(set) = item.strip_prefix('+') {
            let set = set.strip_prefix("dc/").unwrap_or(set);
            names::owned_ipset(set)?;
        } else if let Some((a, b)) = item.split_once('-') {
            let (a, b): (std::net::Ipv4Addr, std::net::Ipv4Addr) =
                (a.parse().map_err(|_| bad())?, b.parse().map_err(|_| bad())?);
            if a > b {
                return Err(bad());
            }
        } else {
            names::ipv4_or_cidr(item).map_err(|_| bad())?;
        }
    }
    Ok(())
}

/// A rule as Proxmox lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule {
    /// Position in its list; shifts when rules above it are added or removed.
    pub pos: u32,
    /// The Nephos rule ID parsed from the comment, `None` for foreign rules.
    pub id: Option<String>,
    /// The listed fields as strings (`type`, `action`, `dport`, ...).
    pub fields: BTreeMap<String, String>,
    pub(crate) digest: Option<String>,
}

fn parse_rules(raw: Vec<BTreeMap<String, Value>>) -> Result<Vec<Rule>> {
    raw.into_iter()
        .map(|m| {
            let pos = m
                .get("pos")
                .and_then(scalar)
                .and_then(|p| p.parse().ok())
                .ok_or_else(|| Error::Decode("rule without a position".into()))?;
            let digest = m.get("digest").and_then(scalar);
            let fields: BTreeMap<String, String> = m
                .iter()
                .filter(|(k, _)| !matches!(k.as_str(), "pos" | "digest" | "ipversion"))
                .filter_map(|(k, v)| scalar(v).map(|v| (k.clone(), v)))
                .collect();
            let id = fields.get("comment").and_then(|c| {
                c.strip_prefix(MARKER)
                    .and_then(|r| r.split(' ').next())
                    .map(str::to_owned)
            });
            Ok(Rule {
                pos,
                id,
                fields,
                digest,
            })
        })
        .collect()
}

/// Fields Nephos may set that are removed when the spec no longer has them.
const OPTIONAL: &[&str] = &[
    "proto", "source", "dest", "sport", "dport", "macro", "iface", "log",
];

/// Fields to set and fields to delete.
type Change = (Vec<(&'static str, String)>, Vec<&'static str>);

/// What to send to bring `existing` to `desired`: fields to set, fields to
/// delete. `None` when they already agree.
fn diff(
    existing: &BTreeMap<String, String>,
    desired: &[(&'static str, String)],
) -> Result<Option<Change>> {
    let mut set = Vec::new();
    for (k, v) in desired {
        let current = match (existing.get(*k), *k) {
            (None, "enable") => Some("1"),
            (c, _) => c.map(String::as_str),
        };
        if current != Some(v.as_str()) {
            if *k == "type" {
                return Err(Error::Config(
                    "a rule's type cannot change; delete the rule and ensure it again".into(),
                ));
            }
            set.push((*k, v.clone()));
        }
    }
    let delete: Vec<&'static str> = OPTIONAL
        .iter()
        .copied()
        .filter(|k| !desired.iter().any(|(d, _)| d == k))
        .filter(|k| {
            existing
                .get(*k)
                .is_some_and(|v| !(*k == "log" && v == "nolog"))
        })
        .collect();
    if set.is_empty() && delete.is_empty() {
        Ok(None)
    } else {
        Ok(Some((set, delete)))
    }
}

impl PveClient {
    /// The rules in the collection at `base` (already validated by the caller).
    pub(crate) async fn rules_at(&self, base: &[&str]) -> Result<Vec<Rule>> {
        parse_rules(self.get(base, &[]).await?)
    }

    /// Create the rule if absent, update it in place if it differs. `true` when
    /// something was sent.
    pub(crate) async fn ensure_rule_at(&self, base: &[&str], spec: &RuleSpec) -> Result<bool> {
        let desired = spec.render();
        let rules = self.rules_at(base).await?;
        let Some(found) = rules.iter().find(|r| r.id.as_deref() == Some(&spec.id)) else {
            let mut form: Vec<(&str, String)> = desired;
            if let Some(p) = spec.pos {
                form.push(("pos", p.to_string()));
            }
            self.send(Method::POST, base, &[], &form).await?;
            return Ok(true);
        };
        let Some((mut set, delete)) = diff(&found.fields, &desired)? else {
            return Ok(false);
        };
        if !delete.is_empty() {
            set.push(("delete", delete.join(",")));
        }
        if let Some(d) = &found.digest {
            set.push(("digest", d.clone()));
        }
        let pos = found.pos.to_string();
        let mut path = base.to_vec();
        path.push(&pos);
        self.send(Method::PUT, &path, &[], &set).await?;
        Ok(true)
    }

    /// Delete every rule with this Nephos ID, one at a time, re-reading between
    /// deletes so positions and the digest are always current.
    pub(crate) async fn delete_rule_at(&self, base: &[&str], id: &str) -> Result<bool> {
        self.delete_rules_where(base, |r| r.id.as_deref() == Some(id))
            .await
    }

    /// Delete every rule in the collection (used before a group is removed).
    pub(crate) async fn flush_rules_at(&self, base: &[&str]) -> Result<bool> {
        self.delete_rules_where(base, |_| true).await
    }

    async fn delete_rules_where(
        &self,
        base: &[&str],
        pick: impl Fn(&Rule) -> bool,
    ) -> Result<bool> {
        let mut deleted = false;
        // a bound, so a misbehaving server cannot keep us here forever
        for _ in 0..1000 {
            let rules = self.rules_at(base).await?;
            let Some(rule) = rules.iter().rev().find(|r| pick(r)) else {
                return Ok(deleted);
            };
            let pos = rule.pos.to_string();
            let mut path = base.to_vec();
            path.push(&pos);
            let query: Vec<(&str, String)> =
                rule.digest.iter().map(|d| ("digest", d.clone())).collect();
            match self.send(Method::DELETE, &path, &query, &[]).await {
                Ok(_) => deleted = true,
                // Proxmox rejects the delete with 500 "detected modified configuration"
                // when the config changed since we read the digest. Re-read and retry.
                Err(Error::Api { .. }) => continue,
                Err(e) => return Err(e),
            }
        }
        Err(Error::Decode("rules did not go away".into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule() -> RuleSpec {
        RuleSpec::new("r1", RuleKind::In, RuleAction::Accept)
    }

    #[test]
    fn specs_are_validated_per_scope() {
        let mut r = rule();
        r.proto = Some("tcp".into());
        r.dport = Some("80,443,8000:8080".into());
        r.source = Some("10.0.0.0/8,192.168.1.1-192.168.1.9,+nx-office".into());
        r.macro_name = None;
        r.iface = Some("net0".into());
        assert!(r.validate(RuleScope::Vm).is_ok());
        assert!(r.validate(RuleScope::Group).is_err()); // iface only on a VM
        assert!(r.validate(RuleScope::Vnet).is_err()); // in is not forward

        let fwd = RuleSpec::new("f", RuleKind::Forward, RuleAction::Drop);
        assert!(fwd.validate(RuleScope::Vnet).is_ok());
        assert!(fwd.validate(RuleScope::Vm).is_err());
    }

    #[test]
    fn group_rules_need_an_owned_group() {
        let ok = RuleSpec::new("g", RuleKind::Group, RuleAction::Group("ng-web".into()));
        assert!(ok.validate(RuleScope::Vm).is_ok());
        assert!(ok.validate(RuleScope::Group).is_err());
        for bad in ["web", "ng web", "ng-web,x", "../ng-x"] {
            let r = RuleSpec::new("g", RuleKind::Group, RuleAction::Group(bad.into()));
            assert!(r.validate(RuleScope::Vm).is_err(), "{bad}");
        }
        let mixed = RuleSpec::new("g", RuleKind::Group, RuleAction::Accept);
        assert!(mixed.validate(RuleScope::Vm).is_err());
        let mixed = RuleSpec::new("g", RuleKind::In, RuleAction::Group("ng-web".into()));
        assert!(mixed.validate(RuleScope::Vm).is_err());
    }

    #[test]
    fn values_cannot_smuggle_other_parameters() {
        let bad: [fn(&mut RuleSpec); 12] = [
            |r| r.id = "a&delete=x".into(),
            |r| r.id = "a b".into(),
            |r| r.note = Some("line\nbreak".into()),
            |r| r.proto = Some("tcp,udp".into()),
            |r| r.proto = Some("all".into()),
            |r| r.source = Some("10.0.0.1&dest=0.0.0.0/0".into()),
            |r| r.source = Some("+office".into()),
            |r| r.dest = Some("10.0.0.1\n".into()),
            |r| r.macro_name = Some("ssh".into()),
            |r| r.macro_name = Some("SSH,x".into()),
            |r| r.iface = Some("net0,delete".into()),
            |r| r.dport = Some("80".into()),
        ];
        for f in bad {
            let mut r = rule();
            f(&mut r);
            assert!(r.validate(RuleScope::Vm).is_err(), "{r:?}");
        }
        let mut r = rule();
        r.proto = Some("udp".into());
        for p in ["0", "70000", "80:70", "80,", "a", "80:", "080", "80;81"] {
            r.dport = Some(p.into());
            assert!(r.validate(RuleScope::Vm).is_err(), "{p}");
        }
    }

    #[test]
    fn diff_sets_changes_and_deletes_dropped_fields() {
        let mut r = rule();
        r.proto = Some("tcp".into());
        r.dport = Some("22".into());
        let desired = r.render();
        let mut existing: BTreeMap<String, String> = desired
            .iter()
            .map(|(k, v)| ((*k).to_owned(), v.clone()))
            .collect();
        assert_eq!(diff(&existing, &desired).unwrap(), None);

        existing.insert("dport".into(), "80".into());
        existing.insert("source".into(), "10.0.0.0/8".into());
        existing.insert("log".into(), "nolog".into());
        let (set, delete) = diff(&existing, &desired).unwrap().unwrap();
        assert_eq!(set, [("dport", "22".to_owned())]);
        assert_eq!(delete, ["source"]);

        existing.insert("type".into(), "out".into());
        assert!(diff(&existing, &desired).is_err());
    }
}
