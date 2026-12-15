//! The pure builders: ARP probe targets, 1:1 NAT pairs and keepalived instances.

use std::collections::BTreeMap;
use std::net::Ipv4Addr;

use nephos_core::ResourceId;
use nephos_proto::{ArpProbeTarget, KeepalivedInstance, OneToOneNat, OneToOneRouting};
use uuid::Uuid;

use crate::rows::{AddressRow, Error};

/// Seconds between ARP probes while an attached address waits for its first
/// result (IP-06). The node paces its cycle with this value; a conflict-free
/// result ends the probes and a conflict ends them for good.
pub const PROBE_INTERVAL_SECONDS: u32 = 30;

/// The exit-node bridge interface carrying a pool's VLAN (IP-01): the pool's
/// uplink on every exit node, e.g. VLAN 40 becomes `vmbr0.40`
/// (`docs/egress-reference.md`).
#[must_use]
pub fn pool_interface(vlan_id: u16) -> String {
    format!("vmbr0.{vlan_id}")
}

/// One ARP probe target per attached address that was never probed (IP-06):
/// the node probes on the pool's uplink until it reports a result. Detached,
/// already probed and conflicting rows are excluded; a pool without a VLAN
/// fails closed. Ordered by address so every exit node gets the same list.
pub fn probes(rows: &[AddressRow]) -> Result<Vec<ArpProbeTarget>, Error> {
    let mut targets = Vec::new();
    for row in rows.iter().filter(|row| row.vm_id.is_some() && !row.probed) {
        let vlan = row.pool.vlan_id.ok_or(Error::MissingVlan(row.pool.id))?;
        targets.push(ArpProbeTarget {
            ip_id: ResourceId::from_uuid(row.ip_id),
            address: row.address,
            interface: pool_interface(vlan),
            interval_seconds: PROBE_INTERVAL_SECONDS,
        });
    }
    targets.sort_by_key(|target| target.address);
    Ok(targets)
}

/// One 1:1 NAT pair per attached address that was probed and came back
/// conflict-free (IP-03): the public address mapped to the Virtual Machine's
/// address through the owning VPC's VRF, with the pool and VPC routing inputs
/// the node's pair policy needs (protocol 1.2 and later). Detached, unprobed
/// and conflicting rows are excluded; a row that cannot be published fails
/// closed. Ordered by `(vrf_id, public_address)` for a stable snapshot.
pub fn pairs(rows: &[AddressRow]) -> Result<Vec<OneToOneNat>, Error> {
    let mut pairs = Vec::new();
    for (row, vm_id) in publishable(rows) {
        let vlan = row.pool.vlan_id.ok_or(Error::MissingVlan(row.pool.id))?;
        let private = row
            .private_address
            .ok_or(Error::MissingPrivateAddress(row.ip_id))?;
        let vpc_id = row.vpc_id.ok_or(Error::MissingVpc(row.ip_id))?;
        let vrf_id = row.vrf_id.ok_or(Error::MissingVpc(row.ip_id))?;
        let subnets = routable_subnets(row, private)?;
        pairs.push(OneToOneNat {
            ip_id: ResourceId::from_uuid(row.ip_id),
            vm_id: ResourceId::from_uuid(vm_id),
            vpc_id: ResourceId::from_uuid(vpc_id),
            public_address: row.address,
            private_address: private,
            vrf_id,
            public_interface: pool_interface(vlan),
            routing: Some(OneToOneRouting {
                pool_subnet: row.pool.subnet,
                pool_gateway: row.pool.gateway,
                vpc_subnets: subnets,
            }),
        });
    }
    pairs.sort_by_key(|pair| (pair.vrf_id, pair.public_address));
    Ok(pairs)
}

/// One keepalived VRRP instance per IP pool that holds at least one
/// publishable address (NET-12): the pool's uplink carries the pool's
/// pseudo-public addresses and the VRRP master holds them, so the pair
/// policy follows the VIP. Both exit nodes derive the same instances, names
/// and ids from the pool id's UUIDv7 random tail (not its timestamp, which
/// nearby pools share); only the priority differs, derived from the host's
/// `exit_priority` (lower exit priority, higher VRRP priority).
pub fn instances(
    rows: &[AddressRow],
    exit_priority: i16,
) -> Result<Vec<KeepalivedInstance>, Error> {
    if !(0..=254).contains(&exit_priority) {
        return Err(Error::ExitPriorityOutOfRange(exit_priority));
    }
    // The lower the exit priority, the higher the VRRP priority, and the map
    // is injective on its range: two nodes with different exit priorities
    // never elect with the same value.
    let priority = u8::try_from(255 - i32::from(exit_priority))
        .map_err(|_| Error::ExitPriorityOutOfRange(exit_priority))?;

    let mut by_pool: BTreeMap<Uuid, (&AddressRow, Vec<Ipv4Addr>)> = BTreeMap::new();
    for (row, _) in publishable(rows) {
        by_pool
            .entry(row.pool.id)
            .or_insert_with(|| (row, Vec::new()))
            .1
            .push(row.address);
    }

    let mut instances = Vec::new();
    let mut names: BTreeMap<String, Uuid> = BTreeMap::new();
    let mut router_ids: BTreeMap<(String, u8), Uuid> = BTreeMap::new();
    for (pool_id, (row, mut addresses)) in by_pool {
        let vlan = row.pool.vlan_id.ok_or(Error::MissingVlan(pool_id))?;
        let interface = pool_interface(vlan);
        addresses.sort_unstable();
        addresses.dedup();
        let name = instance_name(pool_id);
        if let Some(other) = names.insert(name.clone(), pool_id) {
            return Err(Error::InstanceNameCollision(other, pool_id));
        }
        // keepalived addresses one VRID per interface; the id is deterministic
        // from the pool id so both exit nodes agree, and a collision fails
        // closed instead of reusing an id.
        let virtual_router_id = vrrp_id(pool_id);
        if let Some(other) = router_ids.insert((interface.clone(), virtual_router_id), pool_id) {
            return Err(Error::VrrpIdCollision {
                first: other,
                second: pool_id,
                interface,
                virtual_router_id,
            });
        }
        instances.push(KeepalivedInstance {
            name,
            virtual_router_id,
            priority,
            interface,
            virtual_addresses: addresses,
        });
    }
    Ok(instances)
}

/// The rows that may be published — attached, probed and conflict-free — with
/// the attached Virtual Machine's id.
fn publishable(rows: &[AddressRow]) -> Vec<(&AddressRow, Uuid)> {
    rows.iter()
        .filter_map(|row| Some((row, row.vm_id?)))
        .filter(|(row, _)| row.probed && !row.conflict)
        .collect()
}

/// The VPC subnets of one pair, checked the way the node's pair policy needs
/// them: every /24 network address of the owning VPC, including the private
/// address's own /24, none overlapping the pool, and a pool gateway inside
/// the pool subnet.
fn routable_subnets(row: &AddressRow, private: Ipv4Addr) -> Result<Vec<Ipv4Addr>, Error> {
    if !row.pool.subnet.contains(&row.pool.gateway) {
        return Err(Error::InvalidGateway {
            pool: row.pool.id,
            gateway: row.pool.gateway,
            subnet: row.pool.subnet,
        });
    }
    let bad = || Error::Unroutable(row.ip_id);
    if row.vpc_subnets.is_empty() {
        return Err(bad());
    }
    let own = Ipv4Addr::new(
        private.octets()[0],
        private.octets()[1],
        private.octets()[2],
        0,
    );
    if !row.vpc_subnets.contains(&own) || row.pool.subnet.contains(&own) {
        return Err(bad());
    }
    let mut subnets = row.vpc_subnets.clone();
    for subnet in &subnets {
        if subnet.octets()[3] != 0 {
            return Err(bad());
        }
    }
    subnets.sort_unstable();
    subnets.dedup();
    Ok(subnets)
}

/// The keepalived instance name of one pool: stable across hosts because it
/// comes from the pool id alone (IP-01, NET-12).
///
/// The suffix is the last four bytes of the id — the random tail of a UUIDv7
/// (RFC 9562 puts the 48-bit millisecond timestamp in bytes 0..6 and the
/// randomness in bytes 8..16). Reading the tail instead of the leading bytes
/// keeps pools created close together apart: their timestamps, not their
/// tails, are what look alike.
fn instance_name(pool_id: Uuid) -> String {
    let bytes = pool_id.as_bytes();
    let tail = u32::from_be_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]);
    format!("nat-{tail:08x}")
}

/// The VRRP id of one pool: deterministic from the pool id's random tail, in
/// 1..=255.
fn vrrp_id(pool_id: Uuid) -> u8 {
    let bytes = pool_id.as_bytes();
    // `% 255` is 0..=254, so the sum stays in 1..=255 without overflowing u8.
    1 + (u16::from_be_bytes([bytes[8], bytes[9]]) % 255) as u8
}
