//! Ownership rule and validators for SDN and firewall identifiers and values.
//!
//! Ownership (ISO-01/02 for the network): Nephos only touches objects whose ID
//! starts with a reserved prefix. Callers never pass parameter *names*: every
//! request is built from fixed keys, and every value goes through a validator
//! here first, so nothing a caller supplies can become a control parameter.

use std::net::Ipv4Addr;

use serde::{Deserialize, Deserializer};
use serde_json::Value;
use uuid::Uuid;

use crate::error::{Error, GuardViolation, Result};
use crate::guard::valid_name;

/// Prefix of every SDN zone and VNet ID Nephos owns. Proxmox allows 8
/// characters, so this leaves 6 for the derived part (NET-08).
pub const SDN_PREFIX: &str = "nx";
/// Prefix of every security group Nephos owns (`ng<short-id>`, architecture).
pub const GROUP_PREFIX: &str = "ng";
/// Prefix of every IP set Nephos owns.
pub const IPSET_PREFIX: &str = "nx";

/// Longest SDN zone or VNet ID Proxmox accepts.
pub const SDN_ID_MAX: usize = 8;
/// Longest security group name Proxmox accepts.
pub const GROUP_MAX: usize = 18;
/// Longest IP set name Nephos creates.
pub const IPSET_MAX: usize = 32;
/// Largest VXLAN network identifier (24 bits).
pub const VNI_MAX: u32 = 16_777_215;

fn not_owned(kind: &'static str, id: &str, why: String) -> Error {
    GuardViolation::NotOwned {
        kind,
        id: id.to_owned(),
        why,
    }
    .into()
}

/// The prefix rule first (a foreign ID is a guard refusal whatever its
/// spelling), then the syntax.
fn owned(kind: &'static str, id: &str, prefix: &str, max: usize, separators: bool) -> Result<()> {
    if !id.starts_with(prefix) || id.len() == prefix.len() {
        return Err(not_owned(
            kind,
            id,
            format!("IDs must start with `{prefix}`"),
        ));
    }
    let ok = id.len() <= max
        && id.chars().all(|c| {
            c.is_ascii_lowercase() || c.is_ascii_digit() || (separators && matches!(c, '-' | '_'))
        });
    if !ok {
        return Err(Error::Config(format!(
            "invalid {kind} `{id}`: at most {max} characters of a-z, 0-9{}",
            if separators { ", `-`, `_`" } else { "" }
        )));
    }
    Ok(())
}

/// A zone ID Nephos owns.
pub(crate) fn owned_zone(id: &str) -> Result<()> {
    owned("zone", id, SDN_PREFIX, SDN_ID_MAX, false)
}

/// A VNet ID Nephos owns.
pub(crate) fn owned_vnet(id: &str) -> Result<()> {
    owned("vnet", id, SDN_PREFIX, SDN_ID_MAX, false)
}

/// A security group Nephos owns.
pub(crate) fn owned_group(id: &str) -> Result<()> {
    owned("security group", id, GROUP_PREFIX, GROUP_MAX, true)
}

/// The security group name a resource UUID allocates: `ng` followed by the
/// low 64 bits of the UUID as 16 lowercase hex digits. The derivation is
/// deterministic from the row, so a live row is durable allocation evidence
/// for the group at this name.
pub(crate) fn group_name(id: Uuid) -> String {
    format!("{GROUP_PREFIX}{:016x}", id.as_u128() as u64)
}

/// An IP set Nephos owns.
pub(crate) fn owned_ipset(id: &str) -> Result<()> {
    owned("ip set", id, IPSET_PREFIX, IPSET_MAX, true)
}

/// True for IDs that pass the ownership rule, used to filter listings.
pub(crate) fn is_zone(id: &str) -> bool {
    owned_zone(id).is_ok()
}
pub(crate) fn is_vnet(id: &str) -> bool {
    owned_vnet(id).is_ok()
}
pub(crate) fn is_group(id: &str) -> bool {
    owned_group(id).is_ok()
}
pub(crate) fn is_ipset(id: &str) -> bool {
    owned_ipset(id).is_ok()
}

/// A VXLAN ID: 1 to 2^24 - 1.
pub(crate) fn vni(what: &str, v: u32) -> Result<()> {
    if (1..=VNI_MAX).contains(&v) {
        Ok(())
    } else {
        Err(Error::Config(format!(
            "{what} {v} is outside 1..={VNI_MAX}"
        )))
    }
}

/// A shared reference (an EVPN controller, a node) that must be a plain name.
pub(crate) fn name(what: &str, v: &str) -> Result<()> {
    if valid_name(v) {
        Ok(())
    } else {
        Err(Error::Config(format!("invalid {what} `{v}`")))
    }
}

/// A comma list of node names, no duplicates. Empty is allowed only when
/// `non_empty` is false.
pub(crate) fn node_list(what: &str, nodes: &[String], non_empty: bool) -> Result<String> {
    if nodes.is_empty() && non_empty {
        return Err(Error::Config(format!("{what} must not be empty")));
    }
    for (i, n) in nodes.iter().enumerate() {
        name(what, n)?;
        if nodes[..i].contains(n) {
            return Err(Error::Config(format!("{what}: `{n}` is listed twice")));
        }
    }
    Ok(nodes.join(","))
}

/// Free text for descriptions and comments: printable ASCII, no leading or
/// trailing space, at most `max` bytes. No control characters, so nothing can
/// start a new line in Proxmox's config files.
pub(crate) fn text(what: &str, v: &str, max: usize) -> Result<()> {
    let ok = !v.is_empty()
        && v.len() <= max
        && v == v.trim()
        && v.bytes().all(|b| (0x20..0x7f).contains(&b));
    if ok {
        Ok(())
    } else {
        Err(Error::Config(format!(
            "invalid {what}: 1 to {max} printable ASCII characters"
        )))
    }
}

/// An IPv4 network in CIDR form with the host bits zero, `/1` to `/30`.
pub(crate) fn network(v: &str) -> Result<(Ipv4Addr, u8)> {
    let bad = || Error::Config(format!("invalid IPv4 network `{v}`"));
    let (ip, len) = v.split_once('/').ok_or_else(bad)?;
    let ip: Ipv4Addr = ip.parse().map_err(|_| bad())?;
    let len: u8 = len.parse().map_err(|_| bad())?;
    if !(1..=30).contains(&len) || len.to_string() != v.split_once('/').map_or("", |p| p.1) {
        return Err(bad());
    }
    if u32::from(ip) & !mask(len) != 0 {
        return Err(Error::Config(format!("`{v}` has host bits set")));
    }
    Ok((ip, len))
}

fn mask(len: u8) -> u32 {
    u32::MAX << (32 - u32::from(len))
}

/// True when `ip` is a host address inside `net`/`len`.
pub(crate) fn host_in(net: Ipv4Addr, len: u8, ip: Ipv4Addr) -> bool {
    let m = mask(len);
    u32::from(ip) & m == u32::from(net) && ip != net && u32::from(ip) | m != u32::MAX
}

/// An address or network for a firewall rule or IP set entry: `a.b.c.d` or
/// `a.b.c.d/n` (`/0` to `/32`).
pub(crate) fn ipv4_or_cidr(v: &str) -> Result<()> {
    let bad = || Error::Config(format!("invalid address `{v}`"));
    let (ip, len) = match v.split_once('/') {
        Some((ip, len)) => (ip, Some(len)),
        None => (v, None),
    };
    ip.parse::<Ipv4Addr>().map_err(|_| bad())?;
    if let Some(len) = len {
        let n: u8 = len.parse().map_err(|_| bad())?;
        if n > 32 || n.to_string() != len {
            return Err(bad());
        }
    }
    Ok(())
}

/// Build a form from fixed keys only. The key type is `&'static str` on
/// purpose: a caller-controlled string can never become a parameter name.
#[derive(Debug, Default)]
pub(crate) struct Form(Vec<(&'static str, String)>);

impl Form {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn put(&mut self, key: &'static str, value: impl ToString) -> &mut Self {
        self.0.push((key, value.to_string()));
        self
    }

    pub(crate) fn put_opt(&mut self, key: &'static str, value: Option<impl ToString>) -> &mut Self {
        if let Some(v) = value {
            self.put(key, v);
        }
        self
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(crate) fn as_slice(&self) -> &[(&'static str, String)] {
        &self.0
    }
}

/// `0`/`1` as Proxmox writes booleans.
pub(crate) fn flag(b: bool) -> &'static str {
    if b { "1" } else { "0" }
}

/// Proxmox sends numbers as numbers or strings, booleans as `0`/`1`.
pub(crate) fn flex_u32<'de, D: Deserializer<'de>>(
    d: D,
) -> std::result::Result<Option<u32>, D::Error> {
    Ok(match Option::<Value>::deserialize(d)? {
        Some(Value::Number(n)) => n.as_u64().and_then(|n| u32::try_from(n).ok()),
        Some(Value::String(s)) => s.parse().ok(),
        _ => None,
    })
}

pub(crate) fn flex_bool<'de, D: Deserializer<'de>>(d: D) -> std::result::Result<bool, D::Error> {
    Ok(match Option::<Value>::deserialize(d)? {
        Some(Value::Bool(b)) => b,
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0) != 0,
        Some(Value::String(s)) => matches!(s.as_str(), "1" | "true"),
        _ => false,
    })
}

/// A scalar JSON value as the string Proxmox would show for it.
pub(crate) fn scalar(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(flag(*b).to_owned()),
        _ => None,
    }
}

/// Split a Proxmox comma list.
pub(crate) fn split_list(v: Option<&str>) -> Vec<String> {
    v.map(|s| {
        s.split(',')
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(str::to_owned)
            .collect()
    })
    .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sdn_ids_need_the_prefix_and_fit_in_eight_characters() {
        assert!(owned_zone("nxab12").is_ok());
        assert!(owned_vnet("nx123456").is_ok());
        for foreign in ["", "nx", "vmbr0", "zone1", "NXab", "n", "xnx1"] {
            assert!(
                matches!(owned_zone(foreign), Err(Error::Guard(_))),
                "{foreign}"
            );
        }
        // prefixed but malformed: refused too, as configuration errors
        for bad in [
            "nx1234567",
            "nxAB",
            "nx-1",
            "nx/..",
            "nx a",
            "nx1&x=2",
            "nx\n1",
        ] {
            assert!(owned_vnet(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn group_and_ipset_names() {
        assert!(owned_group("ng0a1b2c").is_ok());
        assert!(owned_group("ng-web_1").is_ok());
        assert!(owned_group("web").is_err());
        assert!(owned_group("ng0123456789abcdefg").is_err());
        assert!(owned_ipset("nx-office").is_ok());
        assert!(owned_ipset("office").is_err());
    }

    #[test]
    fn networks_and_hosts() {
        assert!(network("172.16.1.0/24").is_ok());
        for bad in [
            "172.16.1.1/24",
            "172.16.1.0/31",
            "172.16.1.0/0",
            "172.16.1.0",
            "172.16.1.0/024",
            "172.016.1.0/24",
            "172.16.1.0/24,10.0.0.0/8",
        ] {
            assert!(network(bad).is_err(), "{bad}");
        }
        let net: Ipv4Addr = "172.16.1.0".parse().unwrap();
        assert!(host_in(net, 24, "172.16.1.1".parse().unwrap()));
        assert!(!host_in(net, 24, "172.16.1.0".parse().unwrap()));
        assert!(!host_in(net, 24, "172.16.1.255".parse().unwrap()));
        assert!(!host_in(net, 24, "172.16.2.1".parse().unwrap()));
    }

    #[test]
    fn text_is_single_line_printable_ascii() {
        assert!(text("comment", "nephos:rule-1 allow ssh", 255).is_ok());
        for bad in ["", " x", "x ", "a\nb", "a\tb", "caf\u{e9}", "a\0b"] {
            assert!(text("comment", bad, 255).is_err(), "{bad:?}");
        }
        assert!(text("comment", &"x".repeat(256), 255).is_err());
    }

    #[test]
    fn addresses() {
        for ok in ["10.0.0.1", "10.0.0.0/8", "0.0.0.0/0", "10.0.0.1/32"] {
            assert!(ipv4_or_cidr(ok).is_ok(), "{ok}");
        }
        for bad in [
            "10.0.0",
            "10.0.0.1/33",
            "10.0.0.1/",
            "a",
            "10.0.0.1,10.0.0.2",
            "10.0.0.1/08",
        ] {
            assert!(ipv4_or_cidr(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn node_lists_reject_separators_and_duplicates() {
        assert_eq!(
            node_list("exit nodes", &["node-1".into(), "node-2".into()], true).unwrap(),
            "node-1,node-2"
        );
        assert!(node_list("n", &["a,b".into()], true).is_err());
        assert!(node_list("n", &["a".into(), "a".into()], true).is_err());
        assert!(node_list("n", &[], true).is_err());
        assert!(node_list("n", &[], false).is_ok());
    }
}
