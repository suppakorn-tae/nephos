//! Resolves firewall rule peers against a snapshot of live group addresses.

use std::collections::{BTreeMap, BTreeSet};
use std::net::Ipv4Addr;

use ipnet::Ipv4Net;
use uuid::Uuid;

/// The peer stored on a rule. `Any` corresponds to both peer columns being null.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Peer {
    Any,
    Cidr(Ipv4Net),
    Group(Uuid),
}

/// Live groups in the rule owner's project, keyed by group ID. A live group
/// without addresses has an empty set. A missing key means unavailable.
pub type GroupAddresses = BTreeMap<Uuid, BTreeSet<Ipv4Addr>>;

/// Desired peer for an existing rule, or an instruction to remove the rule.
#[derive(Debug, PartialEq, Eq)]
pub enum ResolvedPeer<'a> {
    Any,
    Cidr(Ipv4Net),
    /// Replace this group's IP-set contents with the complete address set.
    /// An empty set matches no addresses.
    IpSet {
        group_id: Uuid,
        addresses: &'a BTreeSet<Ipv4Addr>,
    },
    /// Remove the referencing rule before removing the unavailable group's IP set.
    RemoveRule,
}

/// Resolves one rule using an authoritative snapshot. If loading the snapshot
/// fails, the caller must retry instead of treating a failed read as deletion.
pub fn resolve_peer(peer: Peer, groups: &GroupAddresses) -> ResolvedPeer<'_> {
    match peer {
        Peer::Any => ResolvedPeer::Any,
        Peer::Cidr(cidr) => ResolvedPeer::Cidr(cidr),
        Peer::Group(group_id) => match groups.get(&group_id) {
            Some(addresses) => ResolvedPeer::IpSet {
                group_id,
                addresses,
            },
            None => ResolvedPeer::RemoveRule,
        },
    }
}

#[cfg(test)]
mod tests;
