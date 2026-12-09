//! Admin overview endpoint: `GET /api/admin/overview` (CAP-05, ACC-02, NET-02).
//!
//! One call with the size of the platform: live counts, free /24s and how full
//! each host is. Host numbers come from `nephos_store::hosts::candidates`, the
//! same input the scheduler uses, so they follow the effective limits.

use axum::Json;
use axum::Router;
use axum::extract::State;
use axum::middleware;
use axum::routing::get;
use serde::Serialize;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Caller, Error};

/// Path of `GET /api/admin/overview`.
pub const OVERVIEW_PATH: &str = "/api/admin/overview";

/// Live Virtual Machines by power state.
#[derive(Debug, Serialize, ToSchema)]
pub struct VmCounts {
    /// All live Virtual Machines.
    pub total: i64,
    /// Power state `running`.
    pub running: i64,
    /// Power state `stopped`.
    pub stopped: i64,
    /// Every other power state.
    pub other: i64,
}

/// The /24 slots of the VPC range.
#[derive(Debug, Serialize, ToSchema)]
pub struct SubnetSlots {
    /// The configured VPC range (`network.vpc_range`).
    pub range: String,
    /// Number of /24s in the range.
    pub total: i64,
    /// Subnets that exist.
    pub used: i64,
    /// `total - used`.
    pub free: i64,
}

/// One host's capacity and use.
#[derive(Debug, Serialize, ToSchema)]
pub struct HostCapacityView {
    /// Host id.
    pub id: Uuid,
    /// Host name.
    pub name: String,
    /// The host takes no new Virtual Machines.
    pub maintenance: bool,
    /// `floor(thread limit * overcommit ratio)`.
    pub vcpu_capacity: i64,
    /// vCPUs placed on the host (gateways count one each).
    pub vcpu_used: i64,
    /// Memory Nephos may use on the host, MiB.
    pub memory_capacity_mib: i64,
    /// Memory placed on the host, MiB.
    pub memory_used_mib: i64,
}

/// The platform overview.
#[derive(Debug, Serialize, ToSchema)]
pub struct OverviewView {
    /// Projects not being deleted.
    pub projects: i64,
    /// Live Virtual Machines.
    pub vms: VmCounts,
    /// Live VPCs.
    pub vpcs: i64,
    /// Live subnets.
    pub subnets: i64,
    /// Live gateways.
    pub gateways: i64,
    /// The /24 slots of the VPC range.
    pub subnet_slots: SubnetSlots,
    /// Every host, by name.
    pub hosts: Vec<HostCapacityView>,
}

fn internal(e: impl ToString) -> Error {
    Error::Internal(e.to_string())
}

/// `GET /api/admin/overview` — platform counts and host capacity (administrators).
#[utoipa::path(
    get,
    path = "/api/admin/overview",
    tag = "admin",
    operation_id = "admin_overview",
    responses(
        (status = 200, description = "Platform counts and host capacity", body = OverviewView),
        (status = 401, description = "Not signed in", body = crate::auth::ErrorView),
        (status = 403, description = "Only administrators may read the overview", body = crate::auth::ErrorView),
    )
)]
pub async fn admin_overview(
    State(state): State<AppState>,
    caller: Caller,
) -> Result<Json<OverviewView>, Error> {
    caller.require_admin()?;
    let pool = state.db().pool();
    let projects: i64 =
        sqlx::query_scalar("select count(*) from projects where deleting_at is null")
            .fetch_one(pool)
            .await
            .map_err(internal)?;
    let (vpcs, subnets, gateways): (i64, i64, i64) = sqlx::query_as(
        "select count(*) filter (where kind = 'vpc'), \
                count(*) filter (where kind = 'subnet'), \
                count(*) filter (where kind = 'gateway') \
         from resources where deleting_at is null",
    )
    .fetch_one(pool)
    .await
    .map_err(internal)?;
    let (total, running, stopped): (i64, i64, i64) = sqlx::query_as(
        "select count(*), \
                count(*) filter (where v.power_state = 'running'), \
                count(*) filter (where v.power_state = 'stopped') \
         from resources r join virtual_machines v on v.id = r.id \
         where r.kind = 'vm' and r.deleting_at is null",
    )
    .fetch_one(pool)
    .await
    .map_err(internal)?;
    let range = crate::address_map::configured_range(pool).await?;
    let slots_total = 1_i64 << (24 - i64::from(range.prefix_len().min(24)));
    let used: i64 = sqlx::query_scalar("select count(*) from subnets")
        .fetch_one(pool)
        .await
        .map_err(internal)?;
    let overhead = nephos_store::vm_memory_overhead_mib(pool)
        .await
        .map_err(internal)?;
    let names: Vec<(Uuid, String)> = sqlx::query_as("select id, name from hosts")
        .fetch_all(pool)
        .await
        .map_err(internal)?;
    let candidates = nephos_store::hosts::candidates(pool, overhead)
        .await
        .map_err(internal)?;
    let mut hosts: Vec<HostCapacityView> = candidates
        .iter()
        .map(|c| HostCapacityView {
            id: c.id,
            name: names
                .iter()
                .find(|(id, _)| *id == c.id)
                .map(|(_, n)| n.clone())
                .unwrap_or_default(),
            maintenance: c.maintenance,
            vcpu_capacity: c.vcpu_capacity(),
            vcpu_used: c.used_vcpu,
            memory_capacity_mib: c.memory_limit_mib,
            memory_used_mib: c.used_memory_mib,
        })
        .collect();
    hosts.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(Json(OverviewView {
        projects,
        vms: VmCounts {
            total,
            running,
            stopped,
            other: total - running - stopped,
        },
        vpcs,
        subnets,
        gateways,
        subnet_slots: SubnetSlots {
            range: range.to_string(),
            total: slots_total,
            used,
            free: slots_total - used,
        },
        hosts,
    }))
}

/// Builds the overview sub-router; the route needs a signed-in caller.
pub fn router(state: AppState) -> Router<AppState> {
    Router::new()
        .route(OVERVIEW_PATH, get(admin_overview))
        .layer(middleware::from_fn_with_state(
            state,
            crate::auth::resolve_caller,
        ))
}

#[cfg(test)]
#[path = "admin_overview_tests.rs"]
mod tests;
