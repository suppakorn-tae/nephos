//! Unit tests for the pure 1:1 NAT builders (#734).

use std::net::Ipv4Addr;

use ipnet::Ipv4Net;
use uuid::Uuid;

use super::build::{PROBE_INTERVAL_SECONDS, instances, pairs, pool_interface, probes};
use super::rows::{AddressRow, Error, PoolRow};

/// A deterministic UUID whose first byte is `byte`.
fn id(byte: u8) -> Uuid {
    let mut bytes = [0u8; 16];
    bytes[0] = byte;
    Uuid::from_bytes(bytes)
}

fn pool(vlan_id: Option<u16>) -> PoolRow {
    PoolRow {
        id: id(0x40),
        subnet: "10.10.40.0/24".parse().unwrap(),
        gateway: Ipv4Addr::new(10, 10, 40, 1),
        vlan_id,
    }
}

/// One attached, probed, conflict-free row on pool VLAN 40.
fn row(last_octet: u8) -> AddressRow {
    AddressRow {
        ip_id: id(last_octet),
        address: Ipv4Addr::new(10, 10, 40, last_octet),
        vm_id: Some(id(0xaa)),
        private_address: Some(Ipv4Addr::new(172, 16, 4, 10)),
        probed: true,
        conflict: false,
        vpc_id: Some(id(0xbb)),
        vrf_id: Some(4000),
        vpc_subnets: vec![Ipv4Addr::new(172, 16, 4, 0)],
        pool: pool(Some(40)),
    }
}

#[test]
fn pool_interface_is_the_pool_vlan_on_the_exit_bridge() {
    assert_eq!(pool_interface(40), "vmbr0.40");
    assert_eq!(pool_interface(4094), "vmbr0.4094");
}

#[test]
fn probes_cover_attached_never_probed_rows_in_address_order() {
    let mut late = row(105);
    late.probed = false;
    let mut early = row(101);
    early.probed = false;
    // A probed row and a detached row get no probe.
    let probed = row(102);
    let mut detached = row(103);
    detached.vm_id = None;
    let rows = [late, row(104), early, probed, detached];

    let targets = probes(&rows).expect("probes");
    assert_eq!(targets.len(), 2, "{targets:?}");
    assert_eq!(targets[0].address, Ipv4Addr::new(10, 10, 40, 101));
    assert_eq!(targets[1].address, Ipv4Addr::new(10, 10, 40, 105));
    for target in &targets {
        assert_eq!(target.interface, "vmbr0.40");
        assert_eq!(target.interval_seconds, PROBE_INTERVAL_SECONDS);
    }
    assert_eq!(targets[0].ip_id.as_uuid(), id(101));
}

#[test]
fn probes_fail_closed_without_a_pool_vlan() {
    let mut row = row(101);
    row.probed = false;
    row.pool.vlan_id = None;
    assert_eq!(probes(&[row]), Err(Error::MissingVlan(id(0x40))));
}

#[test]
fn pairs_cover_probed_conflict_free_attached_rows_with_routing() {
    let pair = pairs(&[row(101), row(102)]).expect("pairs");
    assert_eq!(pair.len(), 2);
    assert_eq!(pair[0].public_address, Ipv4Addr::new(10, 10, 40, 101));
    assert_eq!(pair[0].private_address, Ipv4Addr::new(172, 16, 4, 10));
    assert_eq!(pair[0].vm_id.as_uuid(), id(0xaa));
    assert_eq!(pair[0].vpc_id.as_uuid(), id(0xbb));
    assert_eq!(pair[0].vrf_id, 4000);
    assert_eq!(pair[0].public_interface, "vmbr0.40");
    let routing = pair[0].routing.as_ref().expect("routing");
    assert_eq!(
        routing.pool_subnet,
        "10.10.40.0/24".parse::<Ipv4Net>().unwrap()
    );
    assert_eq!(routing.pool_gateway, Ipv4Addr::new(10, 10, 40, 1));
    assert_eq!(routing.vpc_subnets, vec![Ipv4Addr::new(172, 16, 4, 0)]);
}

#[test]
fn pairs_exclude_detached_unprobed_and_conflicting_rows() {
    let mut detached = row(102);
    detached.vm_id = None;
    let mut unprobed = row(103);
    unprobed.probed = false;
    let mut conflict = row(104);
    conflict.conflict = true;
    let rows = [detached, unprobed, conflict, row(101)];
    let pair = pairs(&rows).expect("pairs");
    assert_eq!(pair.len(), 1);
    assert_eq!(pair[0].ip_id.as_uuid(), id(101));
}

#[test]
fn pairs_fail_closed_on_missing_pool_vlan() {
    let mut row = row(101);
    row.pool.vlan_id = None;
    assert_eq!(pairs(&[row]), Err(Error::MissingVlan(id(0x40))));
}

#[test]
fn pairs_fail_closed_on_missing_vm_address_or_vpc() {
    let mut no_private = row(101);
    no_private.private_address = None;
    assert_eq!(
        pairs(&[no_private]),
        Err(Error::MissingPrivateAddress(id(101)))
    );
    let mut no_vpc = row(101);
    no_vpc.vpc_id = None;
    assert_eq!(pairs(&[no_vpc]), Err(Error::MissingVpc(id(101))));
    let mut no_vni = row(101);
    no_vni.vrf_id = None;
    assert_eq!(pairs(&[no_vni]), Err(Error::MissingVpc(id(101))));
}

#[test]
fn pairs_fail_closed_on_unusable_vpc_subnets() {
    // No subnets at all.
    let mut empty = row(101);
    empty.vpc_subnets = Vec::new();
    assert_eq!(pairs(&[empty]), Err(Error::Unroutable(id(101))));
    // The private address's /24 is not among them.
    let mut foreign = row(101);
    foreign.vpc_subnets = vec![Ipv4Addr::new(172, 16, 9, 0)];
    assert_eq!(pairs(&[foreign]), Err(Error::Unroutable(id(101))));
    // A subnet that is not a /24 network address.
    let mut misaligned = row(101);
    misaligned.vpc_subnets = vec![Ipv4Addr::new(172, 16, 4, 0), Ipv4Addr::new(172, 16, 5, 7)];
    assert_eq!(pairs(&[misaligned]), Err(Error::Unroutable(id(101))));
    // A VPC subnet overlapping the pool subnet.
    let mut overlapping = row(101);
    overlapping.pool.subnet = "172.16.4.0/24".parse().unwrap();
    overlapping.pool.gateway = Ipv4Addr::new(172, 16, 4, 1);
    assert_eq!(pairs(&[overlapping]), Err(Error::Unroutable(id(101))));
}

#[test]
fn pairs_fail_closed_on_gateway_outside_the_pool_subnet() {
    let mut row = row(101);
    row.pool.gateway = Ipv4Addr::new(192, 168, 1, 1);
    assert_eq!(
        pairs(&[row]),
        Err(Error::InvalidGateway {
            pool: id(0x40),
            gateway: Ipv4Addr::new(192, 168, 1, 1),
            subnet: "10.10.40.0/24".parse().unwrap(),
        })
    );
}

#[test]
fn pairs_sort_and_dedup_the_vpc_subnets() {
    let mut row = row(101);
    row.vpc_subnets = vec![
        Ipv4Addr::new(172, 16, 6, 0),
        Ipv4Addr::new(172, 16, 4, 0),
        Ipv4Addr::new(172, 16, 4, 0),
    ];
    let pair = pairs(&[row]).expect("pairs");
    assert_eq!(
        pair[0].routing.as_ref().expect("routing").vpc_subnets,
        vec![Ipv4Addr::new(172, 16, 4, 0), Ipv4Addr::new(172, 16, 6, 0)]
    );
}

#[test]
fn instances_hold_one_vip_per_pool_with_derived_priority() {
    let mut second = row(102);
    second.pool = PoolRow {
        id: id(0x41),
        subnet: "10.10.50.0/24".parse().unwrap(),
        gateway: Ipv4Addr::new(10, 10, 50, 1),
        vlan_id: Some(50),
    };
    let mut third = row(103);
    third.pool = second.pool.clone();
    let rows = [row(101), second, third];

    let built = instances(&rows, 10).expect("instances");
    assert_eq!(built.len(), 2);
    // Ordered by pool id; the names and VRRP ids come from the pool id alone.
    assert_eq!(
        built[0].name,
        format!("nat-{}", &id(0x40).simple().to_string()[..8])
    );
    assert_eq!(
        built[0].virtual_router_id,
        1 + (id(0x40).as_bytes()[0] % 255)
    );
    assert_eq!(built[0].interface, "vmbr0.40");
    assert_eq!(
        built[0].virtual_addresses,
        vec![Ipv4Addr::new(10, 10, 40, 101)]
    );
    assert_eq!(built[1].interface, "vmbr0.50");
    assert_eq!(
        built[1].virtual_addresses,
        vec![
            Ipv4Addr::new(10, 10, 40, 102),
            Ipv4Addr::new(10, 10, 40, 103)
        ]
    );
    // Lower exit priority means higher VRRP priority, in 1..=255.
    assert_eq!(built[0].priority, 245);
    assert_eq!(built[1].priority, 245);
}

#[test]
fn instances_exclude_detached_unprobed_and_conflicting_rows() {
    let mut detached = row(102);
    detached.vm_id = None;
    let mut unprobed = row(103);
    unprobed.probed = false;
    let mut conflict = row(104);
    conflict.conflict = true;
    // Only the publishable row keeps its pool in the config.
    let built = instances(&[detached, unprobed, conflict, row(101)], 20).expect("instances");
    assert_eq!(built.len(), 1);
    assert_eq!(
        built[0].virtual_addresses,
        vec![Ipv4Addr::new(10, 10, 40, 101)]
    );
    assert_eq!(built[0].priority, 235);
}

#[test]
fn instances_map_the_whole_exit_priority_range() {
    assert_eq!(
        instances(&[row(101)], 0).expect("instances")[0].priority,
        255
    );
    assert_eq!(
        instances(&[row(101)], 254).expect("instances")[0].priority,
        1
    );
    assert_eq!(
        instances(&[], 10).expect("instances"),
        Vec::new(),
        "no publishable row, no instance"
    );
}

#[test]
fn instances_fail_closed_on_out_of_range_exit_priority() {
    assert_eq!(
        instances(&[row(101)], -1),
        Err(Error::ExitPriorityOutOfRange(-1))
    );
    assert_eq!(
        instances(&[row(101)], 255),
        Err(Error::ExitPriorityOutOfRange(255))
    );
}

#[test]
fn instances_fail_closed_on_a_vrrp_id_collision_on_one_interface() {
    // Two pools on the same VLAN whose ids share the first byte: the derived
    // VRRP ids collide and the second pool must not reuse it.
    let mut bytes = [0u8; 16];
    bytes[0] = 0x40;
    bytes[1] = 0x11;
    let other = Uuid::from_bytes(bytes);
    let mut second = row(102);
    second.pool = PoolRow {
        id: other,
        subnet: "10.10.41.0/24".parse().unwrap(),
        gateway: Ipv4Addr::new(10, 10, 41, 1),
        vlan_id: Some(40),
    };
    assert_eq!(
        instances(&[row(101), second], 10),
        Err(Error::VrrpIdCollision {
            first: id(0x40),
            second: other,
            interface: "vmbr0.40".into(),
            virtual_router_id: 1 + (id(0x40).as_bytes()[0] % 255),
        })
    );
}

#[test]
fn instances_fail_closed_on_a_duplicate_instance_name() {
    // Two pools on different VLANs whose ids share the first eight bytes:
    // the derived names collide even though the VRRP ids may not.
    let mut bytes = [0u8; 16];
    bytes[0] = 0x40;
    bytes[8] = 0x11;
    let other = Uuid::from_bytes(bytes);
    let mut second = row(102);
    second.pool = PoolRow {
        id: other,
        subnet: "10.10.50.0/24".parse().unwrap(),
        gateway: Ipv4Addr::new(10, 10, 50, 1),
        vlan_id: Some(50),
    };
    assert_eq!(
        instances(&[row(101), second], 10),
        Err(Error::InstanceNameCollision(id(0x40), other))
    );
}

#[test]
fn instances_fail_closed_without_a_pool_vlan() {
    let mut row = row(101);
    row.pool.vlan_id = None;
    assert_eq!(instances(&[row], 10), Err(Error::MissingVlan(id(0x40))));
}

#[test]
fn both_exit_nodes_derive_the_same_instances_and_ids() {
    let rows = [row(101), row(102)];
    let master = instances(&rows, 10).expect("instances");
    let backup = instances(&rows, 20).expect("instances");
    assert_eq!(master.len(), backup.len());
    for (mine, theirs) in master.iter().zip(&backup) {
        assert_eq!(mine.name, theirs.name);
        assert_eq!(mine.virtual_router_id, theirs.virtual_router_id);
        assert_eq!(mine.interface, theirs.interface);
        assert_eq!(mine.virtual_addresses, theirs.virtual_addresses);
        assert!(mine.priority > theirs.priority);
    }
}
