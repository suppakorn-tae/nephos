//! Input rows for the 1:1 NAT builders and their fail-closed errors.

use std::net::Ipv4Addr;

use ipnet::Ipv4Net;
use thiserror::Error;
use uuid::Uuid;

/// One IP pool an attached address lives in (`ip_pools`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PoolRow {
    /// `ip_pools.id`.
    pub id: Uuid,
    /// `ip_pools.subnet`.
    pub subnet: Ipv4Net,
    /// `ip_pools.gateway`.
    pub gateway: Ipv4Addr,
    /// `ip_pools.vlan_id`; `None` when the pool has no VLAN yet.
    pub vlan_id: Option<u16>,
}

/// One `pseudo_public_ips` row with its pool and, for an attached row, the
/// Virtual Machine, its address and the owning VPC data. Detached rows carry
/// `None` on the Virtual Machine side; the builders exclude them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AddressRow {
    /// `pseudo_public_ips.id`.
    pub ip_id: Uuid,
    /// `pseudo_public_ips.address`.
    pub address: Ipv4Addr,
    /// `pseudo_public_ips.vm_id`; `None` = detached, never published.
    pub vm_id: Option<Uuid>,
    /// The attached Virtual Machine's address; `None` while it has none.
    pub private_address: Option<Ipv4Addr>,
    /// `pseudo_public_ips.arp_checked_at is not null`.
    pub probed: bool,
    /// `pseudo_public_ips.conflict`: something answered the ARP probe.
    pub conflict: bool,
    /// The VPC the Virtual Machine's subnet belongs to (`vpcs.id`).
    pub vpc_id: Option<Uuid>,
    /// The VPC's L3 VXLAN VNI (`vpcs.vrf_vni`).
    pub vrf_id: Option<u32>,
    /// Every owning VPC subnet as /24 network addresses.
    pub vpc_subnets: Vec<Ipv4Addr>,
    /// The address's pool.
    pub pool: PoolRow,
}

/// Why a row could not be turned into a config section.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum Error {
    #[error("IP pool {0} has no VLAN; the address cannot be published")]
    MissingVlan(Uuid),
    #[error("attached address {0} has no Virtual Machine address")]
    MissingPrivateAddress(Uuid),
    #[error("attached address {0} has no owning VPC")]
    MissingVpc(Uuid),
    #[error("attached address {0} has no usable VPC subnet routing")]
    Unroutable(Uuid),
    #[error("IP pool {pool} gateway {gateway} is not in its subnet {subnet}")]
    InvalidGateway {
        pool: Uuid,
        gateway: Ipv4Addr,
        subnet: Ipv4Net,
    },
    #[error("exit priority {0} is outside 0..=254; the VRRP priority cannot be derived")]
    ExitPriorityOutOfRange(i16),
    #[error("IP pools {first} and {second} collide on VRRP id {virtual_router_id} of {interface}")]
    VrrpIdCollision {
        first: Uuid,
        second: Uuid,
        interface: String,
        virtual_router_id: u8,
    },
    #[error("IP pools {0} and {1} derive the same keepalived instance name")]
    InstanceNameCollision(Uuid, Uuid),
}
