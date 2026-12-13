//! Projects stored rules and exact peer-set contents onto guarded firewall calls.

use std::collections::{BTreeMap, BTreeSet};
use std::net::Ipv4Addr;

use ipnet::IpNet;
use nephos_store::vpc_firewall::{Action, Direction, Protocol};
use pve_client::{IpSetEntrySpec, OwnershipEvidence, PveClient, RuleAction, RuleKind, RuleSpec};
use uuid::Uuid;

use crate::Error;
use crate::peers::{GroupAddresses, Peer, ResolvedPeer, resolve_peer};
use crate::snapshot::RuleRow;

fn set_name(id: Uuid) -> String {
    format!("nxsg{:016x}", id.as_u128() as u64)
}

type PeerSets<'a> = BTreeMap<Uuid, &'a BTreeSet<Ipv4Addr>>;

pub(super) fn plan(
    rows: Vec<RuleRow>,
    peers: &GroupAddresses,
) -> Result<(Vec<RuleSpec>, PeerSets<'_>), Error> {
    let mut rules = Vec::new();
    let mut sets = PeerSets::new();
    for row in rows {
        let peer = match (row.peer_cidr, row.peer_group_id) {
            (None, None) => Peer::Any,
            (Some(IpNet::V4(cidr)), None) => Peer::Cidr(cidr),
            (None, Some(id)) => Peer::Group(id),
            _ => return Err(Error::Invalid("invalid stored security group rule peer")),
        };
        let address = match resolve_peer(peer, peers) {
            ResolvedPeer::Any => None,
            ResolvedPeer::Cidr(cidr) => Some(cidr.to_string()),
            ResolvedPeer::IpSet {
                group_id,
                addresses,
            } => {
                sets.insert(group_id, addresses);
                Some(format!("+dc/{}", set_name(group_id)))
            }
            ResolvedPeer::RemoveRule => continue,
        };
        let (direction, kind) = match row.direction {
            Direction::In => ("in", RuleKind::In),
            Direction::Out => ("out", RuleKind::Out),
        };
        let action = match row.action {
            Action::Accept => RuleAction::Accept,
            Action::Drop => RuleAction::Drop,
            Action::Reject => RuleAction::Reject,
        };
        // API replacements allocate fresh row UUIDs. A direction and slot
        // remain stable across edits and cannot change Proxmox rule type.
        let mut rule = RuleSpec::new(format!("sg-{direction}-{}", row.position), kind, action);
        rule.proto = match row.protocol {
            Protocol::Any => None,
            Protocol::Tcp => Some("tcp".into()),
            Protocol::Udp => Some("udp".into()),
            Protocol::Icmp => Some("icmp".into()),
        };
        match row.direction {
            Direction::In => rule.source = address,
            Direction::Out => rule.dest = address,
        }
        rule.dport = match (row.has_ports, row.first_port, row.last_port) {
            (false, None, None) => None,
            (true, Some(a), Some(b)) if 1 <= a && a <= b && b <= 65535 => Some(if a == b {
                a.to_string()
            } else {
                format!("{a}:{b}")
            }),
            _ => return Err(Error::Invalid("invalid stored security group rule ports")),
        };
        rule.note = row.comment;
        rules.push(rule);
    }
    Ok((rules, sets))
}

pub(super) async fn apply_rules(
    pve: &PveClient,
    id: Uuid,
    group: &str,
    desired: &[RuleSpec],
    evidence: Option<OwnershipEvidence>,
) -> Result<(), Error> {
    // Create the group without the ownership marker: a first attachment must
    // not observe a marker on an empty, half-built group.
    if !pve.ensure_security_group(group, None).await?
        && !pve.owns_security_group(group, id, evidence).await?
    {
        return Err(Error::Firewall(pve_client::Error::Config(
            "security group disappeared during publication".into(),
        )));
    }
    let mut current = pve.group_rules(group).await?;
    current.sort_by_key(|rule| rule.pos);
    let ids = current
        .iter()
        .map(|rule| {
            rule.id.as_deref().ok_or(Error::Invalid(
                "Nephos security group contains a rule without a Nephos ID",
            ))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let desired_ids: BTreeSet<_> = desired.iter().map(|rule| rule.id.as_str()).collect();

    // Proxmox prepends creates. Keep the ordered suffix we can update in
    // place, then ensure the desired list in reverse to prepend its prefix.
    let keep: BTreeSet<_> = ids
        .iter()
        .rev()
        .filter(|id| desired_ids.contains(**id))
        .zip(desired.iter().rev())
        .take_while(|(id, rule)| **id == rule.id)
        .map(|(id, _)| *id)
        .collect();
    let mut seen = BTreeSet::new();
    let mut remove = BTreeSet::new();
    for id in ids {
        if !keep.contains(id) || !seen.insert(id) {
            remove.insert(id);
        }
    }
    // Removing a duplicated suffix entry could leave a gap before retained
    // rules. Rebuild the prefix through the last duplicated slot as well.
    let rebuild = desired
        .iter()
        .rposition(|rule| keep.contains(rule.id.as_str()) && remove.contains(rule.id.as_str()));
    if let Some(last) = rebuild {
        remove.extend(desired[..=last].iter().map(|rule| rule.id.as_str()));
    }
    for id in remove {
        pve.delete_group_rule(group, id).await?;
    }
    for rule in desired.iter().rev() {
        pve.ensure_group_rule(group, rule).await?;
    }
    // Publish the marker only once the group and its rules are installed.
    pve.publish_security_group_owner(group, id).await?;
    Ok(())
}

pub(super) async fn sync_set(
    pve: &PveClient,
    id: Uuid,
    addresses: &BTreeSet<Ipv4Addr>,
) -> Result<(), Error> {
    let name = set_name(id);
    pve.ensure_ipset(&name, None).await?;
    let mut present = BTreeSet::new();
    for entry in pve.ipset_entries(&name).await? {
        let address = entry.cidr.strip_suffix("/32").unwrap_or(&entry.cidr);
        let keep = address.parse::<Ipv4Addr>().ok().is_some_and(|addr| {
            !entry.nomatch && addresses.contains(&addr) && present.insert(addr)
        });
        if !keep {
            pve.delete_ipset_entry(&name, &entry.cidr).await?;
        }
    }
    for addr in addresses.difference(&present) {
        pve.ensure_ipset_entry(
            &name,
            &IpSetEntrySpec {
                cidr: addr.to_string(),
                nomatch: false,
                comment: None,
            },
        )
        .await?;
    }
    Ok(())
}

pub(super) async fn remove_group(
    pve: &PveClient,
    id: Uuid,
    group: &str,
    owners: &[String],
    evidence: Option<OwnershipEvidence>,
) -> Result<(), Error> {
    // Verify ownership before any destructive cleanup: a same-name group whose
    // marker belongs to another resource is left untouched.
    pve.owns_security_group(group, id, evidence).await?;
    let name = set_name(id);
    let qualified = format!("+dc/{name}");
    let unqualified = format!("+{name}");
    let live = pve.list_security_groups().await?;
    // Check actual rules as well as the DB owners. A concurrent spec edit may
    // already have erased a reverse reference while its PVE rule still exists.
    for owner in owners
        .iter()
        .filter(|owner| live.iter().any(|g| g.group == **owner))
    {
        for rule in pve.group_rules(owner).await? {
            let references_peer = ["source", "dest"].iter().any(|field| {
                rule.fields.get(*field).is_some_and(|value| {
                    value
                        .split(',')
                        .any(|peer| peer == qualified || peer == unqualified)
                })
            });
            if references_peer {
                let id = rule.id.as_deref().ok_or(Error::Invalid(
                    "security group peer set is referenced by a rule without a Nephos ID",
                ))?;
                pve.delete_group_rule(owner, id).await?;
            }
        }
    }
    pve.delete_security_group(group).await?;
    pve.delete_ipset(&name).await?;
    Ok(())
}
