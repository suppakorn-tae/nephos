//! Tests rule peer resolution across membership and group lifecycle changes.

use super::*;

const GROUP: Uuid = Uuid::from_u128(1);
const OTHER: Uuid = Uuid::from_u128(2);
const FIRST: Ipv4Addr = Ipv4Addr::new(10, 10, 40, 1);
const SECOND: Ipv4Addr = Ipv4Addr::new(10, 10, 40, 2);
const NEW: Ipv4Addr = Ipv4Addr::new(10, 10, 40, 3);

fn assert_members(groups: &GroupAddresses, addresses: impl IntoIterator<Item = Ipv4Addr>) {
    let addresses = addresses.into_iter().collect();
    let expected = ResolvedPeer::IpSet {
        group_id: GROUP,
        addresses: &addresses,
    };
    for _ in 0..2 {
        assert_eq!(resolve_peer(Peer::Group(GROUP), groups), expected);
    }
}

#[test]
fn member_add_updates_all_references_to_the_same_set() {
    let mut groups = GroupAddresses::from([(GROUP, BTreeSet::from([FIRST]))]);
    assert_members(&groups, [FIRST]);
    groups.get_mut(&GROUP).unwrap().insert(SECOND);
    assert_members(&groups, [FIRST, SECOND]);
}

#[test]
fn member_removal_drops_addresses_and_keeps_empty_group_restricted() {
    let mut groups = GroupAddresses::from([(GROUP, BTreeSet::from([FIRST, SECOND]))]);
    let members = groups.get_mut(&GROUP).unwrap();
    members.remove(&FIRST);
    assert_members(&groups, [SECOND]);
    groups.get_mut(&GROUP).unwrap().clear();
    assert_members(&groups, []);
}

#[test]
fn member_address_change_replaces_old_address() {
    let mut groups = GroupAddresses::from([(GROUP, BTreeSet::from([FIRST, SECOND]))]);
    assert_members(&groups, [FIRST, SECOND]);
    groups.insert(GROUP, BTreeSet::from([NEW, SECOND]));
    assert_members(&groups, [NEW, SECOND]);
}

#[test]
fn group_deletion_removes_only_its_referencing_rules() {
    let mut groups = GroupAddresses::from([
        (GROUP, BTreeSet::from([FIRST])),
        (OTHER, BTreeSet::from([SECOND])),
    ]);
    groups.remove(&GROUP);
    assert_eq!(
        resolve_peer(Peer::Group(GROUP), &groups),
        ResolvedPeer::RemoveRule
    );
    assert_eq!(
        resolve_peer(Peer::Group(OTHER), &groups),
        ResolvedPeer::IpSet {
            group_id: OTHER,
            addresses: &BTreeSet::from([SECOND]),
        },
    );
}

#[test]
fn cidr_and_unrestricted_peers_ignore_membership() {
    let cidr = "10.10.40.0/24".parse().unwrap();
    for groups in [
        GroupAddresses::from([(GROUP, BTreeSet::from([FIRST]))]),
        GroupAddresses::new(),
    ] {
        assert_eq!(
            resolve_peer(Peer::Cidr(cidr), &groups),
            ResolvedPeer::Cidr(cidr)
        );
        assert_eq!(resolve_peer(Peer::Any, &groups), ResolvedPeer::Any);
    }
}
