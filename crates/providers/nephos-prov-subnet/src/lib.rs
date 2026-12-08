//! Provider for kind subnet: VXLAN VNet + SDN subnet.
//!
//! A subnet is one /24 taken from its VPC's range, paired with a Proxmox VNet
//! (its own VNI) and an SDN subnet whose gateway sits on `.1`. The `snat`
//! flag switches internet access on or off per subnet (NET-02, NET-06,
//! NET-07, NET-09, NET-10, UC-15).
//!
//! Every step is idempotent (ARC-03): an allocation already held is reused, an
//! object already staged in Proxmox is left alone, and deleting removes only
//! what this subnet created. The real world is touched exclusively through
//! [`PveClient`](pve_client::PveClient) (ARC-01); the SDN calls are behind the
//! [`Sdn`](sdn::Sdn) trait so the provider can be unit-tested without a
//! Proxmox cluster.

mod alloc;
mod provider;
mod sdn;

use std::net::Ipv4Addr;
use std::time::Duration;

use async_trait::async_trait;
use ipnet::Ipv4Net;
use nephos_core::condition::{Condition, ConditionStatus, ConditionType};
use nephos_core::ids::ResourceId;
use nephos_core::operation::StepOutcome;
use nephos_core::provider::{Outcome, Provider, Step, UserError, ValidationFailure, WaitReason};
use nephos_core::resource::{Phase, Resource};
use nephos_core::utoipa::ToSchema;
use pve_client::PveClient;
use pve_client::SubnetUpdate;
use sdn::{ApplyState, Sdn};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use time::OffsetDateTime;

#[cfg(any(test, feature = "test-util"))]
pub use sdn::FakeSdn;
pub use sdn::PveSdn;

/// The default VPC range subnets are allocated from (NET-02).
pub const DEFAULT_VPC_RANGE: &str = "172.16.0.0/16";
/// First octets of the third byte reserved and never allocated (NET-09).
pub(crate) const RESERVED_OCTETS: u8 = 4;
/// How long to wait before looking again at a slow or failed SDN call.
pub(crate) const RETRY_AFTER: Duration = Duration::from_secs(5);
/// How long to wait before polling an SDN apply task again.
pub(crate) const APPLY_POLL: Duration = Duration::from_secs(3);
/// Largest VXLAN network identifier (24 bits).
pub(crate) const VNI_MAX: i32 = 16_777_215;

/// What the user asks for when creating or updating a subnet.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct Spec {
    /// The VPC this subnet belongs to (its parent resource).
    pub vpc_id: ResourceId,
    /// Chosen /24 inside the VPC range (e.g. `172.16.4.0/24`). `None` means
    /// "suggest the next free /24".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cidr: Option<String>,
    /// Let Proxmox SNAT this subnet's traffic on the exit nodes: internet on.
    /// Off makes the subnet private (NET-07).
    #[serde(default)]
    pub snat: bool,
    /// Chosen VNI (1..=16777215). `None` means derived from the allocated
    /// /24's third octet (NET-06).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vni: Option<i32>,
}

/// What is true about a subnet after it has been applied.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct Status {
    /// Allocated /24; `None` until the allocate step ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cidr: Option<String>,
    /// Assigned VNI.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vni: Option<i32>,
    /// Proxmox VNet ID (`nx……`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vnet_id: Option<String>,
    /// The VNet is staged in Proxmox.
    #[serde(default)]
    pub vnet_created: bool,
    /// The SDN subnet is staged in Proxmox.
    #[serde(default)]
    pub subnet_created: bool,
    /// Effective SNAT / internet access.
    #[serde(default)]
    pub snat: bool,
    /// Something is staged in Proxmox that has not been applied yet.
    #[serde(default)]
    pub needs_apply: bool,
    /// The SDN apply task (UPID) issued for what is staged. Ready is marked
    /// only after it finished.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub apply_task: Option<String>,
    /// The SDN subnet vanished while its SNAT flag was being changed and is
    /// being created again (a failure then waits instead of failing, so a
    /// running guest keeps its gateway).
    #[serde(default)]
    pub recreating: bool,
    /// The removal staged by `delete` was applied.
    #[serde(default)]
    pub removal_applied: bool,
    /// `apply_task` was issued by `delete` for the removal (not a task left
    /// over from `reconcile`, which does not cover it).
    #[serde(default)]
    pub removal_task: bool,
}

/// Services the provider needs while working. `pool` feeds [`nephos_ipam`]
/// allocation; `sdn` stages VNets and subnets in Proxmox (ARC-01); `range`
/// is the VPC /16 to allocate from.
pub struct Ctx {
    pub pool: PgPool,
    pub sdn: Box<dyn Sdn>,
    pub range: Ipv4Net,
}

impl Ctx {
    /// A context backed by the real Proxmox client.
    pub fn new(pool: PgPool, pve: PveClient, range: Ipv4Net) -> Self {
        Self {
            pool,
            sdn: Box::new(PveSdn { pve }),
            range,
        }
    }
}

/// One provider for kind `subnet`.
#[derive(Debug)]
pub struct SubnetProvider;

/// A free VNet id: [`nephos_ipam::derive_vnet_id`] — `nx` plus six hex
/// characters from the random tail of the UUIDv7, the first candidate not in
/// `taken` (SDN ids are at most 8 characters, NET-08). The API's spec store
/// derives the same id for the row it writes (issue #188).
pub(crate) fn pick_vnet_id(id: ResourceId, taken: &[String]) -> Option<String> {
    nephos_ipam::derive_vnet_id(id.as_uuid(), taken)
}

/// The VNI derived from a /24's third octet: unique because each /24 is
/// allocated at most once (NET-06, NET-10).
pub(crate) fn third_octet(cidr: &Ipv4Net) -> u32 {
    u32::from(cidr.addr().octets()[2])
}

/// The gateway of a /24: the first host address, `.1` (NET-02).
pub(crate) fn gateway_of(cidr: &Ipv4Net) -> Ipv4Addr {
    Ipv4Addr::from(u32::from(cidr.addr()) + 1)
}

#[cfg(test)]
mod tests;
