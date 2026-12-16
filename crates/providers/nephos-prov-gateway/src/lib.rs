//! The VPC gateway provider (NET-11): one unprivileged Debian LXC per VPC with
//! a leg in every subnet (`.2`), DHCP/DNS configured by the host agent.

use std::{collections::BTreeMap, sync::Arc};

use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use utoipa::ToSchema;

mod creation;
mod follow;
mod provider;
mod pve;
mod quarantine;
mod rebuild;
mod stale;
mod steps;
mod task;
mod teardown;

pub use pve::GatewayPve;

pub const TEMPLATE_STORAGE: &str = "local";
pub const TEMPLATE_PREFIX: &str = "debian-13-standard";
pub const CORES: u32 = 1;
pub const ROOTFS_GIB: u32 = 2;

/// The gateway takes its configuration from its owning VPC.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct GatewaySpec {
    /// Rebuild requests so far. Each one asks for the container to be built
    /// again on the newest gateway template (UPD-07).
    #[serde(default)]
    pub rebuild: u64,
}

/// Gateway allocations, Proxmox task checkpoint and config progress.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct GatewayStatus {
    #[serde(default)]
    pub ct_vmid: Option<u32>,
    #[serde(default)]
    pub node: Option<String>,
    /// The appliance's volume ID on this node.
    #[serde(default)]
    pub template: Option<String>,
    /// The selected node's template download UPID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) template_task: Option<String>,
    /// The active container's task UPID.
    #[serde(default)]
    pub task: Option<String>,
    /// An unfinished Proxmox task tied to the separately reserved stale VMID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) stale_task: Option<stale::StaleTask>,
    /// VMIDs with a possibly submitted create. Older status has no tracking.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) pending_create_vmids: Option<Vec<u32>>,
    /// When each pending create was recorded, including across a move.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) create_intent_since: BTreeMap<u32, quarantine::IntentSince>,
    /// When teardown began waiting for proof for a VMID without create intent.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) unproven_since: BTreeMap<u32, quarantine::IntentSince>,
    /// Destroy checkpoints and terminal results stay tied to their VMID across moves.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) removals: BTreeMap<u32, teardown::DestroyAttempt>,
    /// A move kept this VMID because the stale reservation was occupied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) fallback_vmid: Option<u32>,
    /// The generation whose container the host agent was told to configure.
    #[serde(default)]
    pub config_bumped_generation: Option<u64>,
    /// Set once the container was created, so a container that later goes
    /// missing is rebuilt (NET-11).
    #[serde(default)]
    pub created: bool,
    /// The newest `spec.rebuild` the container was built for. It reaches
    /// `spec.rebuild` only once the new container runs and is configured.
    #[serde(default)]
    pub rebuilt: u64,
}

pub struct GatewayCtx {
    pub pool: PgPool,
    pub pve: Arc<dyn GatewayPve>,
    #[cfg(test)]
    pub(crate) test_now: Option<time::OffsetDateTime>,
}

impl GatewayCtx {
    pub(crate) fn now(&self) -> time::OffsetDateTime {
        #[cfg(test)]
        if let Some(now) = self.test_now {
            return now;
        }
        time::OffsetDateTime::now_utc()
    }
}

pub struct GatewayProvider;

#[cfg(test)]
mod tests;
