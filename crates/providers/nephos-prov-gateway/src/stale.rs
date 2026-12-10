//! Tracks and cleans up the reservations left behind by gateway moves.

use std::time::{Duration, Instant};

use nephos_core::provider::{Outcome, UserError};
use nephos_ipam::{DEFAULT_VMID_MIN, VmidPurpose, allocate_vmid_in};
use nephos_store::gateways;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::provider::database_error;
use crate::task::{TaskKind, named_wait};
use crate::teardown::{self, Target};
use crate::{GatewayCtx, GatewayStatus};

/// Transfers the outgoing reservation to an empty stale slot.
pub(crate) async fn retire_active_vmid(
    conn: &mut PgConnection,
    id: Uuid,
    old_host: Uuid,
) -> Result<bool, UserError> {
    sqlx::query(
        "update vpc_gateways set stale_ct_vmid = ct_vmid,
                stale_node = (select pve_node from hosts where id = $2), ct_vmid = null
         where id = $1 and stale_ct_vmid is null",
    )
    .bind(id)
    .bind(old_host)
    .execute(conn)
    .await
    .map(|saved| saved.rows_affected() > 0)
    .map_err(database_error)
}

pub(crate) async fn allocate_gateway_vmid(
    conn: &mut PgConnection,
    candidate: i32,
) -> Result<i32, UserError> {
    let min = gateway_vmid_min(&mut *conn).await?.max(candidate);
    allocate_vmid_in(conn, VmidPurpose::Gateway, min)
        .await
        .map_err(database_error)
}

/// Selects the allocator's lowest free candidate for guarded create preflight.
pub(crate) async fn candidate_gateway_vmid(pool: &PgPool, floor: i32) -> Result<u32, UserError> {
    let min = gateway_vmid_min(pool).await?.max(floor);
    sqlx::query_scalar::<_, i32>(
        "select c from (select $1::int as c union all select vmid + 1 from vmids where vmid >= $1) t
         where not exists (select 1 from vmids where vmid = t.c) order by c limit 1",
    )
    .bind(min)
    .fetch_one(pool)
    .await
    .map(|vmid| vmid as u32)
    .map_err(database_error)
}

async fn gateway_vmid_min(db: impl sqlx::PgExecutor<'_>) -> Result<i32, UserError> {
    let min: Option<i32> =
        sqlx::query_scalar("select vmid_min from proxmox_connections order by id limit 1")
            .fetch_optional(db)
            .await
            .map_err(database_error)?;
    Ok(min.unwrap_or(DEFAULT_VMID_MIN).max(DEFAULT_VMID_MIN))
}

#[derive(Clone, Copy)]
pub(crate) enum CleanupMode {
    Reconcile,
    Delete,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize, utoipa::ToSchema)]
pub(crate) struct StaleTask {
    pub(crate) vmid: i32,
    pub(crate) upid: String,
}

/// The saved status can predate a committed move. Attach its task to the
/// reservation for the VMID it was started with.
pub(crate) fn transfer_task(status: &mut GatewayStatus, stale: Option<i32>) {
    if let Some(vmid) = stale
        && status.ct_vmid == Some(vmid as u32)
        && let Some(upid) = status.task.take()
        && TaskKind::of(&upid) != TaskKind::Download
    {
        status.stale_task = Some(StaleTask { vmid, upid });
    }
}

pub(crate) fn old_host_unreachable() -> Outcome {
    named_wait("S4 old gateway host unreachable", Duration::from_secs(30))
}

pub(crate) async fn watch(ctx: &GatewayCtx, id: Uuid, status: &mut GatewayStatus) {
    // Clean up after the replacement takes a distinct ID from the allocator.
    if status.ct_vmid.is_some() {
        let _ = clean_stale(ctx, id, status, Instant::now(), CleanupMode::Reconcile).await;
    }
}

/// Finds and removes only the stored stale container. Reconcile can proceed
/// while its old host is unavailable, whereas delete must retain the reservation.
pub(crate) async fn clean_stale(
    ctx: &GatewayCtx,
    id: Uuid,
    status: &mut GatewayStatus,
    deadline: Instant,
    mode: CleanupMode,
) -> Result<(), Outcome> {
    let result = clean(ctx, id, status, deadline).await;
    match (mode, result) {
        (CleanupMode::Reconcile, Err(outcome)) => {
            tracing::debug!(?outcome, "stale gateway VMID remains reserved");
            Ok(())
        }
        (_, result) => result,
    }
}

async fn clean(
    ctx: &GatewayCtx,
    id: Uuid,
    status: &mut GatewayStatus,
    deadline: Instant,
) -> Result<(), Outcome> {
    let stale: Option<(i32, String)> = sqlx::query_as(
        "select stale_ct_vmid, stale_node from vpc_gateways
         where id = $1 and stale_ct_vmid is not null",
    )
    .bind(id)
    .fetch_optional(&ctx.pool)
    .await
    .map_err(|error| Outcome::Failed(database_error(error)))?;
    let Some((vmid, node)) = stale else {
        status.stale_task = None;
        return Ok(());
    };
    teardown::remove(ctx, id, status, vmid as u32, Target::Stale(&node), deadline).await
}

pub(crate) async fn node_is_healthy(
    pool: &PgPool,
    node: &str,
    allow_unknown: bool,
) -> Result<bool, Outcome> {
    let failed = |error| Outcome::Failed(database_error(error));
    let host: Option<Uuid> = sqlx::query_scalar("select id from hosts where pve_node = $1")
        .bind(node)
        .fetch_optional(pool)
        .await
        .map_err(failed)?;
    let Some(host) = host else {
        return Ok(allow_unknown);
    };
    gateways::host_is_healthy(pool, host)
        .await
        .map_err(|error| Outcome::Failed(database_error(error)))
}
