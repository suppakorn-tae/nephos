//! Read-only host capacity and inventory for the administration overview.

use serde::Serialize;
use utoipa::ToSchema;
use uuid::Uuid;

/// One host's capacity and use.
#[derive(Debug, Serialize, ToSchema)]
pub struct HostCapacityView {
    /// Host id.
    pub id: Uuid,
    /// Host name.
    pub name: String,
    /// The host takes no new Virtual Machines.
    pub maintenance: bool,
    /// The host is an EVPN exit node with this priority (lower is preferred);
    /// absent when it is not marked.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_priority: Option<i16>,
    /// Configured CPU overcommit ratio.
    #[schema(read_only)]
    pub cpu_overcommit_ratio: f64,
    /// Hardware threads available to Nephos, defaulting to all threads.
    #[schema(read_only)]
    pub cpu_thread_limit: u32,
    /// Total hardware threads.
    #[schema(read_only)]
    pub cpu_threads: u32,
    /// Total physical memory, MiB.
    #[schema(read_only)]
    pub memory_mib: i64,
    /// `floor(thread limit * overcommit ratio)`.
    pub vcpu_capacity: i64,
    /// vCPUs placed on the host (gateways count one each).
    pub vcpu_used: i64,
    /// Memory Nephos may use on the host, MiB.
    pub memory_capacity_mib: i64,
    /// Memory placed on the host, MiB.
    pub memory_used_mib: i64,
}
