//! Unit tests for the pure 1:1 NAT builders (#734).

use std::net::Ipv4Addr;

use ipnet::Ipv4Net;
use uuid::Uuid;

use super::build::{PROBE_INTERVAL_SECONDS, instances, pairs, pool_interface, probes};
use super::rows::{AddressRow, Error, PoolRow};

/// Millisecond timestamp prefix of the fixture ids: 2026-01-01T00:00:00Z,
/// written the way a real `uuidv7()` writes it. Every pool id created in the
/// same era shares these leading bytes, and the first eight hex digits of an
/// id created within 65.5 s are identical — the old derivation read exactly
/// those, so fixtures built from them hid the collision.
const FIXTURE_MILLIS: u64 = 1_767_225_600_000;

/// A UUIDv7-shaped fixture id, the shape PostgreSQL's `uuidv7()` and
/// `Uuid::now_v7()` produce: the 48-bit millisecond timestamp in bytes 0..6,
/// version 7 in byte 6, the RFC 9562 variant `10` in byte 8, and the random
/// tail in bytes 8..16. `seed` moves the timestamp by that many milliseconds
/// and seeds the tail, so distinct seeds give distinct ids and ids sort by
/// seed.
fn id(seed: u8) -> Uuid {
    let mut bytes = [0u8; 16];
    let millis = FIXTURE_MILLIS + u64::from(seed);
    bytes[..6].copy_from_slice(&millis.to_be_bytes()[2..]);
    bytes[6] = 0x70 | (seed >> 4);
    bytes[7] = seed;
    // Multiplying by an odd constant is injective, so distinct seeds keep
    // distinct tails; the low 32 bits are the name suffix and the first two
    // tail bytes the VRRP id.
    let tail = u64::from(seed)
        .wrapping_mul(0x9e37_79b9_7f4a_7c15)
        .to_be_bytes();
    bytes[8..].copy_from_slice(&tail);
    bytes[8] = 0x80 | (tail[0] & 0x3f); // RFC 9562 variant `10`.
    Uuid::from_bytes(bytes)
}

/// The same id with another millisecond timestamp: a pool created later whose
/// random tail is identical.
fn with_timestamp(id: Uuid, millis: u64) -> Uuid {
    let mut bytes = *id.as_bytes();
    bytes[..6].copy_from_slice(&millis.to_be_bytes()[2..]);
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

/// A pool with `id` on `vlan`, its gateway the subnet's `.1` address.
fn pool_on(id: Uuid, vlan: u16, subnet: &str) -> PoolRow {
    let subnet: Ipv4Net = subnet.parse().expect("fixture subnet");
    let gateway = Ipv4Addr::from(u32::from(subnet.network()) + 1);
    PoolRow {
        id,
        subnet,
        gateway,
        vlan_id: Some(vlan),
    }
}

/// One attached, probed, conflict-free row in the pool `pool_id` (on `vlan`,
/// `subnet`), its address the subnet's `last_octet`.
fn row_on(pool_id: Uuid, vlan: u16, subnet: &str, last_octet: u8) -> AddressRow {
    let mut row = row(last_octet);
    row.pool = pool_on(pool_id, vlan, subnet);
    let [a, b, c, _] = row.pool.subnet.network().octets();
    row.address = Ipv4Addr::new(a, b, c, last_octet);
    row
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
    // Ordered by pool id: pool `0x40` on VLAN 40, then pool `0x41` on VLAN 50.
    let rows = [
        row(101),
        row_on(id(0x41), 50, "10.10.50.0/24", 102),
        row_on(id(0x41), 50, "10.10.50.0/24", 103),
    ];

    let built = instances(&rows, 10).expect("instances");
    assert_eq!(built.len(), 2);
    // One instance per pool; the name and VRRP id come from the pool id alone,
    // so both exit nodes agree (the exact derivation is pinned below).
    assert!(built[0].name.starts_with("nat-"), "{}", built[0].name);
    assert_ne!(built[0].name, built[1].name);
    assert!((1..=255).contains(&built[0].virtual_router_id));
    assert!((1..=255).contains(&built[1].virtual_router_id));
    assert_eq!(built[0].interface, "vmbr0.40");
    assert_eq!(
        built[0].virtual_addresses,
        vec![Ipv4Addr::new(10, 10, 40, 101)]
    );
    assert_eq!(built[1].interface, "vmbr0.50");
    assert_eq!(
        built[1].virtual_addresses,
        vec![
            Ipv4Addr::new(10, 10, 50, 102),
            Ipv4Addr::new(10, 10, 50, 103)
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
    // Two pools created minutes apart on one VLAN whose random tails share the
    // two bytes the VRRP id is derived from — a 1-in-65536 coincidence, the
    // residual collision the safety net exists for. The second pool must not
    // reuse the id.
    let first = id(0x40);
    let mut bytes = *first.as_bytes();
    bytes[..6].copy_from_slice(&(FIXTURE_MILLIS + 120_000).to_be_bytes()[2..]);
    // Same tail bytes 8..10 (the VRRP id), different name suffix and tail.
    bytes[10] ^= 0xff;
    bytes[12] ^= 0xff;
    let later = Uuid::from_bytes(bytes);
    let second = row_on(later, 40, "10.10.41.0/24", 102);

    let err = instances(&[row(101), second], 10).expect_err("VRRP id collision");
    match err {
        Error::VrrpIdCollision {
            first: a,
            second: b,
            interface,
            virtual_router_id,
        } => {
            assert_eq!(a, first);
            assert_eq!(b, later);
            assert_eq!(interface, "vmbr0.40");
            // The id comes from the shared tail bytes 8..10, in 1..=255.
            assert_eq!(
                virtual_router_id,
                1 + (u16::from_be_bytes([bytes[8], bytes[9]]) % 255) as u8
            );
        }
        other => panic!("expected a VRRP id collision, got {other:?}"),
    }
}

#[test]
fn instances_fail_closed_on_a_duplicate_instance_name() {
    // Two pools on different VLANs whose ids share the last four tail bytes
    // (the name suffix) but were created minutes apart: the names collide even
    // though their VRRP ids need not.
    let first = id(0x40);
    let mut bytes = *first.as_bytes();
    bytes[..6].copy_from_slice(&(FIXTURE_MILLIS + 60_000).to_be_bytes()[2..]);
    bytes[8] ^= 0x01;
    let later = Uuid::from_bytes(bytes);
    let second = row_on(later, 50, "10.10.50.0/24", 102);

    assert_eq!(
        instances(&[row(101), second], 10),
        Err(Error::InstanceNameCollision(first, later))
    );
}

#[test]
fn keepalived_identity_comes_from_the_uuidv7_random_tail() {
    // Pinned derivation (docs/dev-decisions.md): the name suffix is the last
    // four tail bytes and the VRRP id the first two. The leading bytes are the
    // v7 timestamp — identical for every pool created in the same 65.5 s — so
    // reading them collides by construction.
    let pool_id = id(0x40);
    let bytes = pool_id.as_bytes();
    let built = instances(&[row(101)], 10).expect("instances");
    assert_eq!(
        built[0].name,
        format!(
            "nat-{:02x}{:02x}{:02x}{:02x}",
            bytes[12], bytes[13], bytes[14], bytes[15]
        )
    );
    assert_eq!(
        built[0].virtual_router_id,
        1 + (u16::from_be_bytes([bytes[8], bytes[9]]) % 255) as u8
    );
}

#[test]
fn two_pools_created_back_to_back_do_not_share_an_instance_name() {
    // Real `Uuid::now_v7()` ids: both carry the same leading timestamp byte for
    // decades and the same first eight hex digits within 65.5 s. On separate
    // VLANs only the name can collide, and it must not.
    let first_pool = Uuid::now_v7();
    let second_pool = Uuid::now_v7();
    assert_eq!(
        first_pool.as_bytes()[0],
        second_pool.as_bytes()[0],
        "both ids carry the same v7 timestamp byte: {} / {first_pool} {second_pool}",
        first_pool.as_bytes()[0]
    );

    let first = row_on(first_pool, 40, "10.10.40.0/24", 101);
    let second = row_on(second_pool, 50, "10.10.50.0/24", 102);
    let built = instances(&[first, second], 10).expect("two pools, two instances");
    assert_eq!(built.len(), 2);
    assert_ne!(built[0].name, built[1].name);
    assert_eq!(built[0].interface, "vmbr0.40");
    assert_eq!(built[1].interface, "vmbr0.50");
    assert!(
        built.iter().all(|instance| instance.name.len() == 12),
        "{built:?}"
    );
}

#[test]
fn two_pools_created_in_one_millisecond_get_distinct_vrrp_ids_on_one_vlan() {
    // A real `Uuid::now_v7()` and a second id of the same shape drawn in the
    // same millisecond: the whole timestamp prefix is identical, so only the
    // random tail can tell the two pools apart. The second tail picks the next
    // VRRP id, so the pair differs by construction instead of by the 1-in-255
    // chance a random pair collides (which would make this test flaky).
    let first_pool = Uuid::now_v7();
    let mut bytes = *first_pool.as_bytes();
    let first_tail = u16::from_be_bytes([bytes[8], bytes[9]]);
    assert!((0x8000..=0xbfff).contains(&first_tail), "v7 variant bits");
    // Stay inside the variant-valid range `10xxxxxx_xxxxxxxx`.
    let second_tail = if first_tail == 0xbfff {
        0xbffd
    } else {
        first_tail + 1
    };
    let [high, low] = second_tail.to_be_bytes();
    bytes[8] = high;
    bytes[9] = low;
    bytes[12] ^= 0xff; // a different name suffix too, so the name check passes.
    let second_pool = Uuid::from_bytes(bytes);
    assert_ne!(first_pool, second_pool);

    let first = row_on(first_pool, 40, "10.10.40.0/24", 101);
    let second = row_on(second_pool, 40, "10.10.41.0/24", 102);
    let built = instances(&[first, second], 10).expect("distinct VRIDs on one uplink");
    assert_eq!(built.len(), 2);
    assert_eq!(built[0].interface, built[1].interface);
    assert_ne!(built[0].virtual_router_id, built[1].virtual_router_id);
    assert!(
        built
            .iter()
            .all(|instance| (1..=255).contains(&instance.virtual_router_id)),
        "{built:?}"
    );
}

#[test]
fn keepalived_identity_ignores_the_uuidv7_timestamp() {
    // Same random tail, different timestamp: the derived identity is equal, so
    // the builder fails closed instead of handing out two instances that would
    // render under one name.
    let pool_id = id(0x40);
    let later = with_timestamp(pool_id, FIXTURE_MILLIS + 300_000);
    assert_ne!(pool_id.as_bytes()[..6], later.as_bytes()[..6]);
    assert_eq!(pool_id.as_bytes()[8..], later.as_bytes()[8..]);

    assert_eq!(
        instances(&[row(101), row_on(later, 40, "10.10.41.0/24", 102)], 10),
        Err(Error::InstanceNameCollision(pool_id, later))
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
