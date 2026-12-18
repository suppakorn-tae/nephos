//! Admin overview, per-project usage and quota endpoints (CAP-05, ACC-02, ACC-04).

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::ErrorResponse;
use axum::routing::{get, put};
use axum::{Json, Router, middleware};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Caller, Error, ErrorView};

pub(crate) mod host;
mod quota;
pub use host::HostCapacityView;
pub use quota::SetProjectQuotaRequest;

/// Path of `GET /api/admin/overview`.
pub const OVERVIEW_PATH: &str = "/api/admin/overview";

/// Path of `GET /api/admin/project-usage`.
pub const PROJECT_USAGE_PATH: &str = "/api/admin/project-usage";

/// Path of `PUT /api/admin/projects/{id}/quota`.
pub const PROJECT_QUOTA_PATH: &str = "/api/admin/projects/{id}/quota";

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
    /// Allocated pseudo-public IPs, including those pending release.
    pub pseudo_public_ips: i64,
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
    let names: Vec<(Uuid, String, Option<i16>)> =
        sqlx::query_as("select id, name, exit_priority from hosts")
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
                .find(|(id, ..)| *id == c.id)
                .map(|(_, n, _)| n.clone())
                .unwrap_or_default(),
            maintenance: c.maintenance,
            exit_priority: names
                .iter()
                .find(|(id, ..)| *id == c.id)
                .and_then(|(.., p)| *p),
            cpu_overcommit_ratio: c.cpu_overcommit_ratio,
            cpu_thread_limit: c.cpu_thread_limit,
            cpu_threads: c.cpu_threads,
            memory_mib: c.memory_mib,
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
    let usage = sqlx::query_as(PROJECT_USAGE_SQL)
        .bind(None::<Uuid>)
        .fetch_all(state.db().pool())
        .await
        .map_err(internal)?;
    Ok(Json(usage))
}

// Aggregate block volumes independently so attachments do not multiply VM usage.
pub(crate) const PROJECT_USAGE_SQL: &str = "with vm_usage as (
             select r.project_id, count(*) as vms, sum(v.vcpu::bigint)::bigint as vcpu,
                    sum(v.memory_mib::bigint)::bigint as memory_mib,
                    sum(v.boot_disk_gib::bigint)::bigint as disk_gib
             from resources r join virtual_machines v on v.id = r.id
             where r.kind = 'vm' and r.deleting_at is null
                 and ($1::uuid is null or r.project_id = $1)
             group by r.project_id
         ), volume_usage as (
             select r.project_id, sum(b.size_gib) as disk_gib
             from resources r join volumes b on b.id = r.id
             where r.kind = 'volume' and r.deleting_at is null
                 and ($1::uuid is null or r.project_id = $1)
             group by r.project_id
         ), network_usage as (
             select project_id, count(*) filter (where kind = 'vpc') as vpcs,
                    count(*) filter (where kind = 'subnet') as subnets
             from resources
             where kind in ('vpc', 'subnet') and deleting_at is null
                 and ($1::uuid is null or project_id = $1)
             group by project_id
         )
         select p.id, p.name,
                coalesce(v.vms, 0) as vms, coalesce(v.vcpu, 0) as vcpu,
                coalesce(v.memory_mib, 0) as memory_mib,
                coalesce(v.disk_gib, 0) + coalesce(b.disk_gib, 0) as disk_gib,
                coalesce(n.vpcs, 0) as vpcs, coalesce(n.subnets, 0) as subnets,
                (select count(*) from pseudo_public_ips i join resources r on r.id = i.id
                 where r.project_id = p.id) as pseudo_public_ips,
                case when q.project_id is not null then json_build_object(
                    'max_vcpu', q.max_vcpu, 'max_memory_mib', q.max_memory_mib,
                    'max_disk_gib', q.max_disk_gib, 'max_vpcs', q.max_vpcs,
                    'max_subnets_per_vpc', q.max_subnets_per_vpc,
                    'max_pseudo_public_ips', q.max_pseudo_public_ips
                ) end as quota
         from projects p
         left join vm_usage v on v.project_id = p.id
         left join volume_usage b on b.project_id = p.id
         left join network_usage n on n.project_id = p.id
         left join project_quotas q on q.project_id = p.id
         where p.deleting_at is null and ($1::uuid is null or p.id = $1) order by p.name";

/// Replaces a project's quota with caps that may be lower than current usage.
#[utoipa::path(
    put,
    path = "/api/admin/projects/{id}/quota",
    tag = "admin",
    operation_id = "admin_set_project_quota",
    params(("id" = Uuid, Path, description = "The project's id")),
    request_body = SetProjectQuotaRequest,
    responses(
        (status = 200, description = "Live usage and the updated quota", body = ProjectUsageView),
        (status = 400, description = "A quota limit is negative", body = crate::auth::ErrorView),
        (status = 401, description = "Not signed in", body = crate::auth::ErrorView),
        (status = 403, description = "Only administrators may change quotas", body = crate::auth::ErrorView),
        (status = 404, description = "The project does not exist or is being deleted", body = crate::auth::ErrorView),
        (status = 422, description = "Invalid quota fields or values", body = String, content_type = "text/plain"),
    )
)]
pub async fn admin_set_project_quota(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<Uuid>,
    Json(quota): Json<SetProjectQuotaRequest>,
) -> Result<Json<ProjectUsageView>, ErrorResponse> {
    caller.require_admin()?;
    let limits = [
        quota.max_vcpu.map(i64::from),
        quota.max_memory_mib,
        quota.max_disk_gib.map(i64::from),
        quota.max_vpcs.map(i64::from),
        quota.max_subnets_per_vpc.map(i64::from),
        quota.max_pseudo_public_ips.map(i64::from),
    ];
    if limits.iter().flatten().any(|&limit| limit < 0) {
        return Err(Error::BadRequest("quota limits must be non-negative").into());
    }
    let mut tx = state.db().pool().begin().await.map_err(internal)?;
    // Serialize with quota writes, resource writes and project deletion.
    sqlx::query_scalar::<_, Uuid>(
        "select id from projects where id = $1 and deleting_at is null for no key update",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(internal)?
    .ok_or_else(|| {
        let error = "no active project has this id".to_owned();
        (StatusCode::NOT_FOUND, Json(ErrorView { error }))
    })?;
    if limits.iter().all(Option::is_none) {
        sqlx::query("delete from project_quotas where project_id = $1")
            .bind(id)
            .execute(&mut *tx)
            .await
            .map_err(internal)?;
    } else {
        sqlx::query(
            "insert into project_quotas (project_id, max_vcpu, max_memory_mib, max_disk_gib,
                 max_vpcs, max_subnets_per_vpc, max_pseudo_public_ips, updated_by)
             values ($1, $2, $3, $4, $5, $6, $7, $8)
             on conflict (project_id) do update set
                 max_vcpu = excluded.max_vcpu, max_memory_mib = excluded.max_memory_mib,
                 max_disk_gib = excluded.max_disk_gib, max_vpcs = excluded.max_vpcs,
                 max_subnets_per_vpc = excluded.max_subnets_per_vpc,
                 max_pseudo_public_ips = excluded.max_pseudo_public_ips,
                 updated_by = excluded.updated_by, updated_at = now()",
        )
        .bind(id)
        .bind(quota.max_vcpu)
        .bind(quota.max_memory_mib)
        .bind(quota.max_disk_gib)
        .bind(quota.max_vpcs)
        .bind(quota.max_subnets_per_vpc)
        .bind(quota.max_pseudo_public_ips)
        .bind(caller.id())
        .execute(&mut *tx)
        .await
        .map_err(internal)?;
    }
    let usage = sqlx::query_as(PROJECT_USAGE_SQL)
        .bind(Some(id))
        .fetch_one(&mut *tx)
        .await
        .map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    Ok(Json(usage))
}

/// Builds the admin overview and quota routes for signed-in callers.
pub fn router(state: AppState) -> Router<AppState> {
    Router::new()
        .route(OVERVIEW_PATH, get(admin_overview))
        .route(PROJECT_USAGE_PATH, get(admin_project_usage))
        .route(PROJECT_QUOTA_PATH, put(admin_set_project_quota))
        .layer(middleware::from_fn_with_state(
            state,
            crate::auth::resolve_caller,
        ))
}

#[cfg(test)]
#[path = "admin_overview_tests.rs"]
mod tests;
