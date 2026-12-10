//! Reserves fresh gateway VMIDs on moves and cleans up the old reservations.

use std::time::{Duration, Instant};

use nephos_core::provider::{Outcome, UserError};
use nephos_ipam::release_vmid_in;
use nephos_store::gateways;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::provider::{allocate_gateway_vmid, database_error, lock_project_for_vmid};
use crate::steps::remove_found;
use crate::task::{await_task, pve_call_failed, transient_pve_error};
use crate::{GatewayCtx, GatewayStatus};

/// Records the old placement and allocates a fresh ID in the placement transaction.
/// With an occupied stale slot, the move continues to use the current ID.
pub(crate) async fn reserve_move_vmid(
    conn: &mut PgConnection,
    id: Uuid,
    old_host: Uuid,
    vmid: i32,
) -> Result<i32, UserError> {
    let saved = sqlx::query(
        "update vpc_gateways set stale_ct_vmid = ct_vmid,
                stale_node = (select pve_node from hosts where id = $2)
         where id = $1 and stale_ct_vmid is null",
    )
    .bind(id)
    .bind(old_host)
    .execute(&mut *conn)
    .await
    .map_err(database_error)?;
    if saved.rows_affected() == 0 {
        return Ok(vmid);
    }
    let new_vmid = allocate_gateway_vmid(conn).await?;
    sqlx::query("update vpc_gateways set ct_vmid = $2 where id = $1")
        .bind(id)
        .bind(new_vmid)
        .execute(conn)
        .await
        .map_err(database_error)?;
    Ok(new_vmid)
}

#[derive(Clone, Copy)]
pub(crate) enum CleanupMode {
    Reconcile,
    Delete,
}

impl CleanupMode {
    fn defer(self) -> Result<(), Outcome> {
        match self {
            Self::Reconcile => Ok(()),
            Self::Delete => Err(old_host_unreachable()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize, utoipa::ToSchema)]
pub(crate) struct StaleTask {
    vmid: i32,
    upid: String,
}

pub(crate) fn old_host_unreachable() -> Outcome {
    Outcome::Wait(
        "old gateway host unreachable".into(),
        Duration::from_secs(30),
    )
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
    let stale: Option<(i32, String)> = sqlx::query_as(
        "select stale_ct_vmid, stale_node from vpc_gateways
         where id = $1 and stale_ct_vmid is not null",
    )
    .bind(id)
    .fetch_optional(&ctx.pool)
    .await
    .map_err(|error| Outcome::Failed(database_error(error)))?;
    let checkpoint = status.stale_task.take();
    let Some((vmid, node)) = stale else {
        return Ok(());
    };
    let mut checkpoint = checkpoint
        .filter(|task| task.vmid == vmid)
        .map(|task| task.upid);
    let result = finish_cleanup(ctx, id, vmid, &node, &mut checkpoint, deadline, mode).await;
    status.stale_task = checkpoint.map(|upid| StaleTask { vmid, upid });
    result
}

async fn finish_cleanup(
    ctx: &GatewayCtx,
    id: Uuid,
    vmid: i32,
    node: &str,
    checkpoint: &mut Option<String>,
    deadline: Instant,
    mode: CleanupMode,
) -> Result<(), Outcome> {
    let pending = checkpoint.is_some();
    if pending {
        if !old_host_is_healthy(&ctx.pool, node)
            .await
            .map_err(Outcome::Failed)?
        {
            return mode.defer();
        }
        if let Some(error) = await_task(ctx.pve.as_ref(), checkpoint, deadline).await? {
            return Err(Outcome::Failed(error));
        }
    }
    let found = match ctx.pve.find_lxc(vmid as u32).await {
        Ok(None) => {
            return release_stale(&ctx.pool, id, vmid)
                .await
                .map_err(Outcome::Failed);
        }
        Err(error) if !transient_pve_error(&error) => {
            return Err(pve_call_failed("find the stale gateway container", error));
        }
        found => found,
    };
    if !pending
        && !old_host_is_healthy(&ctx.pool, node)
            .await
            .map_err(Outcome::Failed)?
    {
        return mode.defer();
    }
    found.map_err(|error| pve_call_failed("find the stale gateway container", error))?;
    remove_found(ctx, checkpoint, vmid as u32, deadline).await?;
    // A task log that disappears is inconclusive. The guarded lookup must
    // confirm the container is gone before the number can be reused.
    if ctx
        .pve
        .find_lxc(vmid as u32)
        .await
        .map_err(|error| pve_call_failed("confirm stale gateway removal", error))?
        .is_some()
    {
        return Err(Outcome::Wait(
            "waiting for the stale gateway container to disappear".into(),
            Duration::from_secs(5),
        ));
    }
    release_stale(&ctx.pool, id, vmid)
        .await
        .map_err(Outcome::Failed)
}

async fn old_host_is_healthy(pool: &PgPool, node: &str) -> Result<bool, UserError> {
    let old_host: Option<Uuid> = sqlx::query_scalar("select id from hosts where pve_node = $1")
        .bind(node)
        .fetch_optional(pool)
        .await
        .map_err(database_error)?;
    let Some(host) = old_host else {
        return Ok(false);
    };
    gateways::host_is_healthy(pool, host)
        .await
        .map_err(database_error)
}

async fn release_stale(pool: &PgPool, id: Uuid, vmid: i32) -> Result<(), UserError> {
    let mut tx = pool.begin().await.map_err(database_error)?;
    lock_project_for_vmid(&mut tx, id).await?;
    let cleared = sqlx::query(
        "update vpc_gateways set stale_ct_vmid = null, stale_node = null
         where id = $1 and stale_ct_vmid = $2",
    )
    .bind(id)
    .bind(vmid)
    .execute(&mut *tx)
    .await
    .map_err(database_error)?;
    if cleared.rows_affected() > 0 {
        release_vmid_in(&mut tx, vmid)
            .await
            .map_err(database_error)?;
    }
    tx.commit().await.map_err(database_error)
}
