//! Resolves and renders 1:1 NAT pair routing without changing host routes.

use std::collections::{BTreeMap, BTreeSet};
use std::net::Ipv4Addr;

use nephos_core::ResourceId;
use nephos_proto::{NatRule, OneToOneNat};
use serde::Deserialize;
use thiserror::Error;

use crate::host::{Host, HostError, run_ok};

pub(crate) const RETURN_MARK: &str = "0x80000000";

#[derive(Debug, Error)]
pub enum PairError {
    #[error("1:1 NAT rule {ip_id}: {reason}")]
    Invalid {
        ip_id: ResourceId,
        reason: &'static str,
    },
    #[error("1:1 NAT link inventory: {0}")]
    Links(#[from] serde_json::Error),
    #[error("{0}")]
    Policy(String),
    #[error(transparent)]
    Host(#[from] HostError),
}

pub(crate) fn invalid(rule: &OneToOneNat, reason: &'static str) -> PairError {
    PairError::Invalid {
        ip_id: rule.ip_id,
        reason,
    }
}

pub(crate) struct Pair<'a> {
    pub rule: &'a OneToOneNat,
    pub vrf: String,
    pub bridges: BTreeSet<String>,
    pub table: u32,
}

#[derive(Deserialize)]
struct Link {
    ifname: String,
    master: Option<String>,
    linkinfo: Option<LinkInfo>,
}

#[derive(Deserialize)]
struct LinkInfo {
    info_kind: Option<String>,
    #[serde(default)]
    info_data: serde_json::Value,
}

impl Link {
    fn kind(&self) -> Option<&str> {
        self.linkinfo.as_ref()?.info_kind.as_deref()
    }

    fn data(&self, field: &str) -> Option<u64> {
        self.linkinfo.as_ref()?.info_data.get(field)?.as_u64()
    }
}

// Names are rendered into both nft and ip-batch syntax. Exclude wildcards,
// option-like names and any characters that would require escaping.
pub(crate) fn safe_name(name: &str) -> bool {
    (1..=15).contains(&name.len())
        && !name.starts_with('-')
        && !matches!(name, "." | "..")
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte))
}

fn unique<T>(mut matches: impl Iterator<Item = T>) -> Option<T> {
    let first = matches.next()?;
    matches.next().is_none().then_some(first)
}

#[cfg(test)]
pub(crate) fn resolve<'a>(
    rules: &'a [NatRule],
    host: &impl Host,
) -> Result<Vec<Pair<'a>>, PairError> {
    resolve_each(rules, host)?.into_iter().collect()
}

#[cfg(test)]
pub(crate) fn resolve_each<'a>(
    rules: &'a [NatRule],
    host: &impl Host,
) -> Result<Vec<Result<Pair<'a>, PairError>>, PairError> {
    Ok(resolve_all(rules, host)?.pairs)
}

/// The pairs plus the bridges of every VRF on the host, from the same link
/// snapshot, so hairpin rules need no second discovery call.
pub(crate) struct Resolved<'a> {
    pub pairs: Vec<Result<Pair<'a>, PairError>>,
    /// VRF device name to the safe names of the bridges directly enslaved to it.
    pub vrf_bridges: BTreeMap<String, BTreeSet<String>>,
}

pub(crate) fn resolve_all<'a>(
    rules: &'a [NatRule],
    host: &impl Host,
) -> Result<Resolved<'a>, PairError> {
    let mut pairs: Vec<_> = rules
        .iter()
        .filter_map(|rule| match rule {
            NatRule::OneToOne(pair) => Some(pair),
            NatRule::EgressSnat(_) => None,
        })
        .collect();
    if pairs.is_empty() {
        return Ok(Resolved {
            pairs: Vec::new(),
            vrf_bridges: BTreeMap::new(),
        });
    }
    pairs.sort_by_key(|pair| {
        (
            pair.vrf_id,
            pair.public_address,
            pair.private_address,
            &pair.public_interface,
        )
    });
    let (mut public, mut private) = (BTreeSet::new(), BTreeSet::new());
    let mut vpcs = BTreeMap::new();
    let mut vnis = BTreeMap::new();
    for pair in &pairs {
        if !(1..=65535).contains(&pair.vrf_id) || !safe_name(&pair.public_interface) {
            return Err(invalid(pair, "invalid VNI or pool interface"));
        }
        if !public.insert(pair.public_address) || private.contains(&pair.public_address) {
            return Err(invalid(pair, "duplicate or overlapping public address"));
        }
        // The marked return lookup has only a source address to distinguish
        // guests. NET-02 guarantees that VPC subnet allocations never overlap.
        if !private.insert(pair.private_address) || public.contains(&pair.private_address) {
            return Err(invalid(pair, "ambiguous private address"));
        }
        if let Some(vpc) = vpcs.insert(pair.vrf_id, pair.vpc_id)
            && vpc != pair.vpc_id
        {
            return Err(invalid(pair, "VNI shared by different VPCs"));
        }
        if let Some(vni) = vnis.insert(pair.vpc_id, pair.vrf_id)
            && vni != pair.vrf_id
        {
            return Err(invalid(pair, "VPC bound to different VNIs"));
        }
    }
    // One detailed snapshot supplies both VXLAN IDs and bridge membership.
    let output = run_ok(host, "ip", &["-j", "-d", "link", "show"], None)?;
    let links: Vec<Link> = serde_json::from_str(&output.stdout)?;
    let mut tables = BTreeMap::new();
    let mut vrf_bridges: BTreeMap<_, BTreeSet<_>> = links
        .iter()
        .filter(|link| link.kind() == Some("vrf"))
        .map(|link| (link.ifname.clone(), BTreeSet::new()))
        .collect();
    for link in links.iter().filter(|link| link.kind() == Some("bridge")) {
        if let Some(bridges) = link
            .master
            .as_ref()
            .and_then(|vrf| vrf_bridges.get_mut(vrf))
            && safe_name(&link.ifname)
        {
            bridges.insert(link.ifname.clone());
        }
    }
    Ok(Resolved {
        pairs: pairs
            .into_iter()
            .map(|rule| bind(rule, &links, host, &mut tables))
            .collect(),
        vrf_bridges,
    })
}

fn bind<'a>(
    rule: &'a OneToOneNat,
    links: &[Link],
    host: &impl Host,
    tables: &mut BTreeMap<String, u32>,
) -> Result<Pair<'a>, PairError> {
    let named = |name: &str| unique(links.iter().filter(|link| link.ifname == name));
    named(&rule.public_interface)
        .filter(|link| link.master.is_none() && link.kind() != Some("vrf"))
        .ok_or_else(|| invalid(rule, "missing or enslaved pool interface"))?;
    let tunnel = unique(links.iter().filter(|link| {
        link.kind() == Some("vxlan")
            && link.ifname.starts_with("vrfvx_")
            && link.data("id") == Some(u64::from(rule.vrf_id))
    }))
    .ok_or_else(|| invalid(rule, "missing or ambiguous PVE VXLAN for VNI"))?;
    let zone = &tunnel.ifname["vrfvx_".len()..];
    let bridge = format!("vrfbr_{zone}");
    let vrf = format!("vrf_{zone}");
    if zone.is_empty() || !safe_name(&tunnel.ifname) || !safe_name(&bridge) || !safe_name(&vrf) {
        return Err(invalid(rule, "invalid PVE VRF interface name"));
    }
    if tunnel.master.as_deref() != Some(&bridge)
        || !named(&bridge).is_some_and(|link| {
            link.kind() == Some("bridge") && link.master.as_deref() == Some(&vrf)
        })
        || !named(&vrf).is_some_and(|link| link.kind() == Some("vrf"))
    {
        return Err(invalid(rule, "broken PVE VXLAN to VRF binding"));
    }
    let bridges: BTreeSet<_> = links
        .iter()
        .filter(|link| link.kind() == Some("bridge") && link.master.as_deref() == Some(&vrf))
        .map(|link| link.ifname.clone())
        .collect();
    if bridges
        .iter()
        .any(|name| !safe_name(name) || named(name).is_none())
    {
        return Err(invalid(rule, "invalid or ambiguous VPC bridge name"));
    }
    let table = if let Some(&table) = tables.get(&vrf) {
        table
    } else {
        let output = run_ok(host, "ip", &["vrf", "show", &vrf], None)?;
        let mut words = output.stdout.split_whitespace();
        let table = words
            .next()
            .filter(|name| *name == vrf)
            .and_then(|_| words.next()?.parse::<u32>().ok())
            .filter(|table| !matches!(table, 0 | 253..=255))
            .filter(|_| words.next().is_none())
            .ok_or_else(|| invalid(rule, "missing or invalid live VRF routing table"))?;
        let owners = links.iter().filter(|link| {
            link.kind() == Some("vrf") && link.data("table") == Some(u64::from(table))
        });
        if unique(owners).is_none_or(|link| link.ifname != vrf) {
            return Err(invalid(rule, "VRF routing table is shared or changed"));
        }
        tables.insert(vrf.clone(), table);
        table
    };
    Ok(Pair {
        rule,
        vrf,
        bridges,
        table,
    })
}

/// Pool routing inputs supplied by the policy owner (#894).
pub(crate) struct PoolRouting<'a> {
    pub network: Ipv4Addr,
    pub prefix: u8,
    pub gateway: Ipv4Addr,
    pub return_table: u32,
    pub vpc_subnets: &'a [Ipv4Addr],
}

impl Pair<'_> {
    pub(crate) fn pool_subnets(
        &self,
        pool: &PoolRouting<'_>,
    ) -> Result<BTreeSet<Ipv4Addr>, PairError> {
        let OneToOneNat {
            public_address,
            private_address,
            ..
        } = self.rule;
        let PoolRouting {
            network,
            prefix,
            gateway,
            return_table,
            vpc_subnets,
        } = *pool;
        let bad_pool = || invalid(self.rule, "missing or invalid pool routing inputs");
        if !(16..=30).contains(&prefix)
            || matches!(return_table, 0 | 98 | 253..=255)
            || return_table == self.table
        {
            return Err(bad_pool());
        }
        let mask = u32::MAX << (32 - prefix);
        let network_id = u32::from(network);
        let usable = |ip: Ipv4Addr| {
            let ip = u32::from(ip);
            ip & mask == network_id && ip != network_id && ip != (network_id | !mask)
        };
        if !usable(*public_address) || !usable(gateway) || gateway == *public_address {
            return Err(bad_pool());
        }
        let subnets: BTreeSet<_> = vpc_subnets.iter().copied().collect();
        let [a, b, c, host] = private_address.octets();
        if !subnets.contains(&Ipv4Addr::new(a, b, c, 0))
            || matches!(host, 0 | 255)
            || subnets.iter().any(|subnet| {
                let subnet = u32::from(*subnet);
                subnet & 255 != 0
                    || subnet & mask == network_id
                    || network_id & 0xffffff00 == subnet
            })
        {
            return Err(bad_pool());
        }
        Ok(subnets)
    }

    /// Ordered install text for the renderer fixture.
    #[cfg(test)]
    pub(crate) fn render_policy(&self, pool: &PoolRouting<'_>) -> Result<String, PairError> {
        let subnets = self.pool_subnets(pool)?;
        let OneToOneNat {
            private_address,
            public_interface,
            vrf_id,
            ..
        } = self.rule;
        let PoolRouting {
            network,
            prefix,
            gateway,
            return_table,
            ..
        } = *pool;
        let mut out = String::new();
        for subnet in subnets {
            out.push_str(&format!(
                "ip -4 route replace throw {subnet}/24 table {return_table}\n"
            ));
        }
        let table = self.table;
        out.push_str(&format!(
            "ip -4 route replace {network}/{prefix} dev {public_interface} scope link table {return_table}
ip -4 route replace default via {gateway} dev {public_interface} table {return_table}
ip -4 rule add pref 860 from {private_address}/32 fwmark {RETURN_MARK}/{RETURN_MARK} lookup {return_table} realms {vrf_id}
ip -4 rule add pref 801 iif {public_interface} to {private_address}/32 prohibit
ip -4 rule add pref 800 iif {public_interface} to {private_address}/32 lookup {table} suppress_prefixlength 0 realms {vrf_id}
"
        ));
        Ok(out)
    }
}
