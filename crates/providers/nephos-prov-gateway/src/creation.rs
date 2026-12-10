//! Durable gateway create intent for VMIDs that may still be claimed by Proxmox.

use std::time::{Duration, Instant};

use nephos_core::provider::{Outcome, UserError};
use nephos_store::gateways;
use pve_client::{Error as PveError, LxcCreate};
use sqlx::{PgPool, types::Json};
use uuid::Uuid;

use crate::provider::{database_error, lock_project_for_vmid};
use crate::task::{Completion, TaskKind, poll_checkpoint, pve_call_failed};
use crate::{GatewayCtx, GatewayStatus, stale, steps};

/// Reserves the first VMID after provisioning has a host, template and subnet.
pub(crate) async fn reserve_initial_vmid(
    pool: &PgPool,
    id: Uuid,
    host_id: Uuid,
) -> Result<u32, Outcome> {
    let failed = |error| Outcome::Failed(database_error(error));
    let mut tx = pool.begin().await.map_err(failed)?;
    if lock_project_for_vmid(&mut tx, id)
        .await
        .map_err(Outcome::Failed)?
    {
        return Err(steps::deletion_in_progress());
    }
    let vmid: Option<Option<i32>> = sqlx::query_scalar(
        "select ct_vmid from vpc_gateways where id = $1 and host_id = $2 for update",
    )
    .bind(id)
    .bind(host_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(failed)?;
    steps::ensure_wanted(&mut *tx, id).await?;
    let Some(vmid) = vmid else {
        return Err(placement_changed());
    };
    if !gateways::host_is_healthy(&mut *tx, host_id)
        .await
        .map_err(|error| Outcome::Failed(database_error(error)))?
    {
        return Err(placement_changed());
    }
    let vmid = if let Some(vmid) = vmid {
        vmid
    } else {
        let vmid = stale::allocate_gateway_vmid(&mut tx)
            .await
            .map_err(Outcome::Failed)?;
        sqlx::query("update vpc_gateways set ct_vmid = $2 where id = $1")
            .bind(id)
            .bind(vmid)
            .execute(&mut *tx)
            .await
            .map_err(failed)?;
        vmid
    };
    tx.commit().await.map_err(failed)?;
    Ok(vmid as u32)
}

fn placement_changed() -> Outcome {
    Outcome::Wait("gateway placement changed".into(), Duration::from_secs(5))
}

pub(crate) fn unresolved_create() -> Outcome {
    Outcome::Wait(
        "gateway container create outcome is unknown".into(),
        Duration::from_secs(30),
    )
}

fn create_task(status: &GatewayStatus) -> bool {
    status
        .task
        .as_deref()
        .is_some_and(|task| TaskKind::of(task).can_create_container())
}

pub(crate) fn unresolved(status: &GatewayStatus, vmid: u32) -> bool {
    status
        .pending_create_vmids
        .as_ref()
        .is_some_and(|vmids| vmids.contains(&vmid))
        || (status.ct_vmid == Some(vmid) && create_task(status))
}

/// Record intent before the request. The worker may lose the response or
/// stop before the engine can persist the returned task.
pub(crate) async fn submit(
    ctx: &GatewayCtx,
    id: Uuid,
    status: &mut GatewayStatus,
    request: &LxcCreate,
    deadline: Instant,
) -> Result<(), Outcome> {
    if unresolved(status, request.vmid) {
        return Err(unresolved_create());
    }
    let mut pending = status.pending_create_vmids.clone().unwrap_or_default();
    pending.push(request.vmid);
    // A checkpoint for an earlier create of this VMID cannot resolve this one.
    // Preserve checkpoints for other VMIDs so they can still be cleaned up.
    let saved = sqlx::query(
        "update resources set status = jsonb_set(status - array_remove(array[
             case when status->'ct_vmid' = $3 then 'task' end,
             case when status#>'{stale_task,vmid}' = $3 then 'stale_task' end,
             case when status->'fallback_vmid' = $3 then 'fallback_vmid' end
         ], null) #- array['removals', $4], '{pending_create_vmids}', $2)
         where id = $1 and deleting_at is null
           and status #> array['removals', $4] is not distinct from $5",
    )
    .bind(id)
    .bind(Json(&pending))
    .bind(Json(request.vmid))
    .bind(request.vmid.to_string())
    .bind(status.removals.get(&request.vmid).map(Json))
    .execute(&ctx.pool)
    .await
    .map_err(|error| Outcome::Failed(database_error(error)))?;
    if saved.rows_affected() == 0 {
        return Err(Outcome::Wait(
            "gateway deletion or removal state changed".into(),
            Duration::from_secs(5),
        ));
    }
    status.pending_create_vmids = Some(pending);
    status.removals.remove(&request.vmid);
    if status.fallback_vmid == Some(request.vmid) {
        status.fallback_vmid = None;
    }
    match ctx.pve.create_lxc(request).await {
        Ok(upid) => status.task = upid.map(|upid| upid.to_string()),
        Err(error) => {
            // The client only returns these errors before submitting the POST.
            if matches!(error, PveError::Guard(_) | PveError::Config(_)) {
                confirm(&ctx.pool, id, status, request.vmid).await?;
            }
            return Err(pve_call_failed("create the gateway container", error));
        }
    }
    match await_active(ctx, id, status, deadline).await? {
        Some(error) => Err(Outcome::Failed(error)),
        None => Ok(()),
    }
}

/// A failed or missing create can leave a config outside the pool. Keep its intent.
pub(crate) async fn await_active(
    ctx: &GatewayCtx,
    id: Uuid,
    status: &mut GatewayStatus,
    deadline: Instant,
) -> Result<Option<UserError>, Outcome> {
    let is_create = create_task(status);
    match poll_checkpoint(ctx.pve.as_ref(), &mut status.task, deadline).await? {
        Completion::Finished(error) => {
            if is_create
                && error.is_none()
                && let Some(vmid) = status.ct_vmid
            {
                confirm(&ctx.pool, id, status, vmid).await?;
            }
            Ok(error)
        }
        Completion::Missing => {
            if !is_create {
                status.task = None;
            }
            Ok(None)
        }
    }
}

/// Record a successful create or an unlocked container found on the selected node.
pub(crate) async fn confirm(
    pool: &PgPool,
    id: Uuid,
    status: &mut GatewayStatus,
    vmid: u32,
) -> Result<(), Outcome> {
    if status
        .pending_create_vmids
        .as_ref()
        .is_none_or(|vmids| vmids.contains(&vmid))
    {
        let mut pending = status.pending_create_vmids.clone().unwrap_or_default();
        pending.retain(|&pending| pending != vmid);
        sqlx::query(
            "update resources set status = jsonb_set(status, '{pending_create_vmids}', $2)
                     where id = $1",
        )
        .bind(id)
        .bind(Json(&pending))
        .execute(pool)
        .await
        .map_err(|error| Outcome::Failed(database_error(error)))?;
        status.pending_create_vmids = Some(pending);
    }
    if status.ct_vmid == Some(vmid) && create_task(status) {
        status.task = None;
    }
    Ok(())
}

/// Delete can load its typed status before a concurrent reconcile finishes.
/// Reload intent and the checkpoints together after waiting for reconcile.
pub(crate) async fn reload(
    pool: &PgPool,
    id: Uuid,
    status: &mut GatewayStatus,
) -> Result<(), Outcome> {
    let saved: Option<Json<GatewayStatus>> =
        sqlx::query_scalar("select status from resources where id = $1")
            .bind(id)
            .fetch_optional(pool)
            .await
            .map_err(|error| Outcome::Failed(database_error(error)))?;
    let saved = saved.map(|Json(status)| status).unwrap_or_default();
    (status.ct_vmid, status.task) = (saved.ct_vmid, saved.task);
    status.stale_task = saved.stale_task;
    status.pending_create_vmids = saved.pending_create_vmids;
    status.removals = saved.removals;
    status.fallback_vmid = saved.fallback_vmid;
    Ok(())
}
