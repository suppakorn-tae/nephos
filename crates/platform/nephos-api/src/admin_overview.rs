//! Admin overview and per-project usage endpoints (CAP-05, ACC-02, ACC-04).
//!
//! One call with the size of the platform: live counts, free /24s and how full
//! each host is. Host numbers come from `nephos_store::hosts::candidates`, the
//! same input the scheduler uses, so they follow the effective limits.

use axum::Json;
use axum::Router;
use axum::extract::State;
use axum::middleware;
use axum::routing::get;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Caller, Error};

/// Path of `GET /api/admin/overview`.
pub const OVERVIEW_PATH: &str = "/api/admin/overview";

/// Path of `GET /api/admin/project-usage`.
pub const PROJECT_USAGE_PATH: &str = "/api/admin/project-usage";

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

/// One project's live resource usage and configured quota.
#[derive(Debug, Serialize, ToSchema, sqlx::FromRow)]
pub struct ProjectUsageView {
    /// Project ID.
    pub id: Uuid,
    /// Project name.
    pub name: String,
    /// Live Virtual Machines.
    pub vms: i64,
    /// vCPUs allocated to live Virtual Machines.
    pub vcpu: i64,
    /// Memory allocated to live Virtual Machines, in MiB.
    pub memory_mib: i64,
    /// Boot disk capacity allocated to live Virtual Machines, in GiB.
    pub disk_gib: i64,
    /// Live VPCs.
    pub vpcs: i64,
    /// Live subnets.
    pub subnets: i64,
    /// Null when the project has no quota row.
    #[schema(required = true)]
    #[sqlx(json(nullable))]
    pub quota: Option<QuotaView>,
}

/// Configured project caps. A null limit means unlimited.
#[derive(Debug, Deserialize, Serialize, ToSchema)]
pub struct QuotaView {
    #[schema(required = true)]
    pub max_vcpu: Option<i32>,
    #[schema(required = true)]
    pub max_memory_mib: Option<i64>,
    #[schema(required = true)]
    pub max_disk_gib: Option<i32>,
    #[schema(required = true)]
    pub max_vpcs: Option<i32>,
    #[schema(required = true)]
    pub max_subnets_per_vpc: Option<i32>,
    #[schema(required = true)]
    pub max_pseudo_public_ips: Option<i32>,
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

/// `GET /api/admin/project-usage` returns usage and quotas by project name.
#[utoipa::path(
    get,
    path = "/api/admin/project-usage",
    tag = "admin",
    operation_id = "admin_project_usage",
    responses(
        (status = 200, description = "Live usage and quota for each active project, ordered by name", body = Vec<ProjectUsageView>),
        (status = 401, description = "Not signed in", body = crate::auth::ErrorView),
        (status = 403, description = "Only administrators may read project usage", body = crate::auth::ErrorView),
    )
)]
pub async fn admin_project_usage(
    State(state): State<AppState>,
    caller: Caller,
) -> Result<Json<Vec<ProjectUsageView>>, Error> {
    caller.require_admin()?;
    let usage = sqlx::query_as(
        "with vm_usage as (
             select r.project_id, count(*) as vms, sum(v.vcpu::bigint)::bigint as vcpu,
                    sum(v.memory_mib::bigint)::bigint as memory_mib,
                    sum(v.boot_disk_gib::bigint)::bigint as disk_gib
             from resources r join virtual_machines v on v.id = r.id
             where r.kind = 'vm' and r.deleting_at is null
             group by r.project_id
         ), network_usage as (
             select project_id, count(*) filter (where kind = 'vpc') as vpcs,
                    count(*) filter (where kind = 'subnet') as subnets
             from resources
             where kind in ('vpc', 'subnet') and deleting_at is null
             group by project_id
         )
         select p.id, p.name,
                coalesce(v.vms, 0) as vms, coalesce(v.vcpu, 0) as vcpu,
                coalesce(v.memory_mib, 0) as memory_mib, coalesce(v.disk_gib, 0) as disk_gib,
                coalesce(n.vpcs, 0) as vpcs, coalesce(n.subnets, 0) as subnets,
                case when q.project_id is not null then json_build_object(
                    'max_vcpu', q.max_vcpu, 'max_memory_mib', q.max_memory_mib,
                    'max_disk_gib', q.max_disk_gib, 'max_vpcs', q.max_vpcs,
                    'max_subnets_per_vpc', q.max_subnets_per_vpc,
                    'max_pseudo_public_ips', q.max_pseudo_public_ips
                ) end as quota
         from projects p
         left join vm_usage v on v.project_id = p.id
         left join network_usage n on n.project_id = p.id
         left join project_quotas q on q.project_id = p.id
         where p.deleting_at is null
         order by p.name",
    )
    .fetch_all(state.db().pool())
    .await
    .map_err(internal)?;
    Ok(Json(usage))
}

/// Builds the admin overview and usage sub-router for signed-in callers.
pub fn router(state: AppState) -> Router<AppState> {
    Router::new()
        .route(OVERVIEW_PATH, get(admin_overview))
        .route(PROJECT_USAGE_PATH, get(admin_project_usage))
        .layer(middleware::from_fn_with_state(
            state,
            crate::auth::resolve_caller,
        ))
}

#[cfg(test)]
#[path = "admin_overview_tests.rs"]
mod tests;
