//! Reads and changes exact IPv4 policy entries owned by the NAT pair journal.

mod recovery;

use std::collections::BTreeSet;
use std::net::Ipv4Addr;

use serde_json::{Value, json};

use crate::egress::pairs::PairError;
use crate::host::{Host, run_ok};

use super::{HAIRPIN_MARK, PairPolicy, RETURN_MARK};

/// A routing protocol tag on both the rules and the routes, so a coincident
/// preference or prefix owned by another process cannot match a deletion.
const PROTOCOL: &str = "242";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::keepalived) struct Entry {
    kind: Kind,
    args: String,
    key: Value,
    protocol: &'static str,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::keepalived) enum Kind {
    Rule,
    Route,
}

impl Entry {
    fn new(kind: Kind, args: String, key: Value) -> Self {
        Self::tagged(kind, args, key, PROTOCOL)
    }

    pub(in crate::keepalived) fn tagged(
        kind: Kind,
        args: String,
        mut key: Value,
        protocol: &'static str,
    ) -> Self {
        key["protocol"] = json!(protocol);
        Self {
            kind,
            args,
            key,
            protocol,
        }
    }

    fn snapshot(&self, host: &impl Host) -> Result<Vec<Value>, PairError> {
        match self.kind {
            Kind::Rule => rules(host),
            Kind::Route => routes(host),
        }
    }

    pub(in crate::keepalived) fn matches(&self, row: &Value) -> bool {
        let (Some(key), Some(row)) = (self.key.as_object(), row.as_object()) else {
            return false;
        };
        key.iter().all(|(name, value)| row.get(name) == Some(value))
            && row.keys().all(|name| {
                key.contains_key(name)
                    || match self.kind {
                        Kind::Rule => name == "iif_detached",
                        Kind::Route => name == "flags",
                    }
            })
    }

    pub(in crate::keepalived) fn legacy(&self) -> Self {
        let protocol = match self.kind {
            Kind::Rule => "0",
            Kind::Route => "3",
        };
        Self::tagged(self.kind, self.args.clone(), self.key.clone(), protocol)
    }

    fn can_delete(&self, rows: &[Value]) -> bool {
        if self.kind == Kind::Rule && self.protocol == "0" {
            // Linux treats protocol 0 as a wildcard and can match extra selectors.
            return rows
                .iter()
                .find(|row| {
                    row["priority"] == self.key["priority"]
                        && row["table"] == self.key["table"]
                        && ["src", "srclen", "dst", "dstlen"].into_iter().all(|field| {
                            self.key
                                .get(field)
                                .is_none_or(|value| value == "all" || &row[field] == value)
                        })
                })
                .is_some_and(|row| self.matches(row));
        }
        if self.kind != Kind::Route || self.protocol != "3" {
            return true;
        }
        // `ip route del` selects by destination, table, gateway, device and
        // protocol; flags such as onlink and a metric are not part of the
        // selection. A row sharing those selectors but carrying other
        // identity is not verified ours, so the deletion stays ambiguous.
        rows.iter()
            .filter(|row| {
                ["dst", "table", "gateway", "dev", "protocol"]
                    .into_iter()
                    .all(|field| {
                        self.key
                            .get(field)
                            .is_none_or(|value| row.get(field) == Some(value))
                    })
            })
            .all(|row| self.matches(row) && self.verified_route(row))
    }

    /// A legacy route row this code can claim: it carries only the identity
    /// the migration configures — no onlink or other flags, no metric.
    fn verified_route(&self, row: &Value) -> bool {
        row.get("flags")
            .and_then(Value::as_array)
            .is_none_or(Vec::is_empty)
            && row.get("metric").is_none_or(Value::is_null)
    }

    pub(super) fn change(&self, host: &impl Host, verb: &str) -> Result<(), PairError> {
        let object = match self.kind {
            Kind::Rule => "rule",
            Kind::Route => "route",
        };
        let mut args = vec!["-4", object, verb];
        args.extend(self.args.split_ascii_whitespace());
        args.extend(["protocol", self.protocol]);
        run_ok(host, "ip", &args, None)?;
        Ok(())
    }
}

impl PairPolicy {
    /// The four rules of one pair, in the order the journal has always
    /// addressed them: reply (860), prohibit (801), ingress (800), hairpin
    /// (840). The hairpin rule is appended last so every existing position
    /// keeps its rule; `840` must stay below `860`, because a paired guest's
    /// hairpin packet also carries the return mark and the reply rule would
    /// otherwise swallow it into the pool table.
    pub(super) fn rules(&self) -> [Entry; 4] {
        let Self {
            guest,
            realm,
            vrf_table,
            return_table,
            ..
        } = self;
        let dev = &self.pool.dev;
        let mark = format!("{RETURN_MARK}/{RETURN_MARK}");
        let ingress = format!("iif {dev} to {guest}/32");
        [
            Entry::new(
                Kind::Rule,
                format!(
                    "pref 860 from {guest}/32 fwmark {mark} lookup {return_table} realms {realm}"
                ),
                json!({"priority":860,"src":guest,"fwmark":RETURN_MARK,"fwmask":RETURN_MARK,
                    "table":return_table.to_string(),"flow_to":realm.to_string()}),
            ),
            Entry::new(
                Kind::Rule,
                format!("pref 801 {ingress} prohibit"),
                json!({"priority":801,"src":"all","iif":dev,"dst":guest,"action":"8"}),
            ),
            Entry::new(
                Kind::Rule,
                format!(
                    "pref 800 {ingress} lookup {vrf_table} suppress_prefixlength 0 realms {realm}"
                ),
                json!({"priority":800,"src":"all","iif":dev,"dst":guest,
                    "table":vrf_table.to_string(),"suppress_prefixlen":0,"flow_to":realm.to_string()}),
            ),
            Entry::new(
                Kind::Rule,
                format!(
                    "pref 840 fwmark {HAIRPIN_MARK}/{HAIRPIN_MARK} to {guest}/32 lookup {vrf_table} suppress_prefixlength 0 realms {realm}"
                ),
                json!({"priority":840,"src":"all","fwmark":HAIRPIN_MARK,"fwmask":HAIRPIN_MARK,
                    "dst":guest,"table":vrf_table.to_string(),"suppress_prefixlen":0,
                    "flow_to":realm.to_string()}),
            ),
        ]
    }

    pub(super) fn routes(&self) -> Vec<Entry> {
        let table = self.return_table.to_string();
        let super::Pool {
            dev,
            prefix,
            gateway,
            subnets,
        } = &self.pool;
        let mut routes: Vec<_> = subnets
            .iter()
            .map(|subnet| {
                let dst = format!("{subnet}/24");
                Entry::new(
                    Kind::Route,
                    format!("throw {dst} table {table}"),
                    json!({"type":"9","dst":dst,"table":table,"scope":"0"}),
                )
            })
            .collect();
        routes.extend([
            Entry::new(Kind::Route, format!("{prefix} dev {dev} scope link table {table}"),
                json!({"type":"1","dst":prefix,"table":table,"scope":"253","dev":dev})),
            Entry::new(Kind::Route, format!("default via {gateway} dev {dev} table {table}"),
                json!({"type":"1","dst":"default","table":table,"scope":"0","dev":dev,"gateway":gateway})),
        ]);
        routes
    }
}

#[derive(Default)]
pub(in crate::keepalived) struct Inventory {
    pub(in crate::keepalived) rules: Vec<Value>,
    pub(in crate::keepalived) routes: Vec<Value>,
    vrfs: BTreeSet<u32>,
    pub(super) addresses: BTreeSet<(String, Ipv4Addr)>,
}

impl Inventory {
    pub(super) fn read(host: &impl Host) -> Result<Self, PairError> {
        Ok(Self {
            rules: rules(host)?,
            routes: routes(host)?,
            vrfs: vrf_tables(host)?,
            addresses: addresses(host)?,
        })
    }

    pub(in crate::keepalived) fn holds(&self, dev: &str, vip: Ipv4Addr) -> bool {
        self.addresses.contains(&(dev.to_owned(), vip))
    }

    pub(in crate::keepalived) fn gateway(&self, subnet: Ipv4Addr) -> Option<Ipv4Addr> {
        self.addresses
            .iter()
            .find_map(|(_, ip)| (ip.octets()[..3] == subnet.octets()[..3]).then_some(*ip))
    }

    pub(super) fn blocked_tables(&self, installed: &[PairPolicy]) -> BTreeSet<u32> {
        let managed: Vec<_> = installed
            .iter()
            .flat_map(|p| {
                let [return_rule, _, _, hairpin_rule] = p.rules();
                p.routes().into_iter().chain([return_rule, hairpin_rule])
            })
            .collect();
        let mut blocked = self.vrfs.clone();
        blocked.extend(
            self.rules
                .iter()
                .chain(&self.routes)
                .filter(|row| !managed.iter().any(|entry| entry.matches(row)))
                .filter_map(|row| row["table"].as_str()?.parse::<u32>().ok()),
        );
        blocked
    }

    fn entries(&mut self, entry: &Entry) -> &mut Vec<Value> {
        match entry.kind {
            Kind::Rule => &mut self.rules,
            Kind::Route => &mut self.routes,
        }
    }

    fn rows(&self, entry: &Entry) -> &[Value] {
        match entry.kind {
            Kind::Rule => &self.rules,
            Kind::Route => &self.routes,
        }
    }

    pub(in crate::keepalived) fn has(&self, entry: &Entry) -> bool {
        self.rows(entry)
            .iter()
            .filter(|row| entry.matches(row))
            .count()
            == 1
    }

    pub(in crate::keepalived) fn contains(&self, entry: &Entry) -> bool {
        self.rows(entry).iter().any(|row| entry.matches(row))
    }

    pub(in crate::keepalived) fn remove(
        &mut self,
        host: &impl Host,
        entry: &Entry,
    ) -> Result<(), PairError> {
        let rows = self.entries(entry);
        let mut count = rows.iter().filter(|row| entry.matches(row)).count();
        while count > 0 {
            if !entry.can_delete(rows) {
                let kind = if entry.kind == Kind::Rule {
                    "rule"
                } else {
                    "route"
                };
                return Err(PairError::Policy(format!(
                    "legacy routing {kind} overlaps a foreign {kind}"
                )));
            }
            let deleted = entry.change(host, "del");
            let actual = entry.snapshot(host)?;
            let remaining = actual.iter().filter(|row| entry.matches(row)).count();
            *rows = actual;
            if remaining >= count {
                deleted?;
                return Err(PairError::Policy(format!(
                    "routing entry still present: {}",
                    entry.args
                )));
            }
            count = remaining;
        }
        Ok(())
    }

    pub(in crate::keepalived) fn add(
        &mut self,
        host: &impl Host,
        entry: &Entry,
    ) -> Result<(), PairError> {
        if !self.has(entry) {
            self.remove(host, entry)?;
            // An exclusive add cannot replace a route another process installed
            // after our inventory. Keep ingress closed if the add fails.
            match entry.change(host, "add") {
                Ok(()) => self.entries(entry).push(entry.key.clone()),
                Err(error) => {
                    // An already-existing entry only counts once we verify its
                    // full identity. The kernel error text can be localized.
                    *self.entries(entry) = entry.snapshot(host)?;
                    if !self.has(entry) {
                        return Err(error);
                    }
                }
            }
        }
        Ok(())
    }
}

pub(super) fn rules(host: &impl Host) -> Result<Vec<Value>, PairError> {
    dump(host, &["-4", "-j", "-d", "-N", "rule", "show"])
}

fn routes(host: &impl Host) -> Result<Vec<Value>, PairError> {
    dump(
        host,
        &["-4", "-j", "-d", "-N", "route", "show", "table", "all"],
    )
}

pub(super) fn vrf_tables(host: &impl Host) -> Result<BTreeSet<u32>, PairError> {
    Ok(dump(host, &["-j", "-d", "link", "show", "type", "vrf"])?
        .iter()
        .filter_map(|link| {
            link.pointer("/linkinfo/info_data/table")?
                .as_u64()?
                .try_into()
                .ok()
        })
        .collect())
}

fn dump(host: &impl Host, args: &[&str]) -> Result<Vec<Value>, PairError> {
    let output = run_ok(host, "ip", args, None)?;
    serde_json::from_str(&output.stdout).map_err(Into::into)
}

pub(in crate::keepalived) fn addresses(
    host: &impl Host,
) -> Result<BTreeSet<(String, Ipv4Addr)>, PairError> {
    let mut addresses = BTreeSet::new();
    for link in dump(host, &["-4", "-j", "addr", "show"])? {
        if let (Some(dev), Some(addrs)) = (link["ifname"].as_str(), link["addr_info"].as_array()) {
            addresses.extend(
                addrs.iter().filter_map(|addr| {
                    Some((dev.to_owned(), addr["local"].as_str()?.parse().ok()?))
                }),
            );
        }
    }
    Ok(addresses)
}
