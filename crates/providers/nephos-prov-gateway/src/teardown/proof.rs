//! Polls destroy checkpoints and releases a reservation only on matching proof.

use std::time::Duration;

use nephos_core::provider::Outcome;
use nephos_ipam::release_vmid_in;
use pve_client::{Upid, VmidOccupancy};
use sqlx::types::Json;
use uuid::Uuid;

use super::{DestroyAttempt, Target, awaiting_proof, db_failed};
use crate::provider::lock_project_for_vmid;
use crate::task::{TaskKind, missing_task, named_wait};
use crate::{GatewayCtx, GatewayStatus, creation};

/// Return true when teardown is complete, or false to inspect the container.
pub(super) async fn advance_destroy(
    ctx: &GatewayCtx,
    id: Uuid,
    status: &mut GatewayStatus,
    vmid: u32,
    target: Target<'_>,
) -> Result<bool, Outcome> {
    let (task, unproven) = match status.removals.get(&vmid) {
        Some(DestroyAttempt::Running(task)) => (task, false),
        Some(DestroyAttempt::RunningUnproven(task)) => (task, true),
        Some(DestroyAttempt::Succeeded(_)) if has_destroy_proof(status, vmid) => {
            release_if_proven(ctx, id, status, vmid, target).await?;
            return Ok(true);
        }
        Some(DestroyAttempt::Succeeded(_)) => {
            save_attempt(ctx, id, status, vmid, Some(DestroyAttempt::Submitting)).await?;
            return Ok(false);
        }
        _ => return Ok(false),
    };
    let Some(upid) = matching_destroy(task, vmid) else {
        save_attempt(ctx, id, status, vmid, Some(DestroyAttempt::Submitting)).await?;
        return Ok(false);
    };
    let result = match ctx.pve.task_status(&upid).await {
        Ok(result) => result,
        Err(error) if missing_task(&error) => {
            save_attempt(ctx, id, status, vmid, Some(DestroyAttempt::Submitting)).await?;
            return Ok(false);
        }
        Err(error) => {
            tracing::warn!(%error, %upid, "gateway destroy result is unavailable");
            // Keep the checkpoint for the next poll. Guarded absence can still
            // quarantine this VMID if the node's task history is unavailable.
            return Ok(false);
        }
    };
    if result.status == "running" {
        return Err(named_wait(
            format!("S4 destroy task {upid}"),
            Duration::from_secs(5),
        ));
    }
    if result.status != "stopped" || result.exitstatus.is_none() {
        return Ok(false);
    }
    if unproven {
        // A later worker's OK does not establish the outcome of the earlier DELETE.
        save_attempt(ctx, id, status, vmid, Some(DestroyAttempt::Submitting)).await?;
        return Ok(false);
    }
    if result.exitstatus.as_deref() != Some("OK") {
        save_attempt(ctx, id, status, vmid, None).await?;
        return Err(awaiting_proof());
    }
    save_attempt(
        ctx,
        id,
        status,
        vmid,
        Some(DestroyAttempt::Succeeded(upid.to_string())),
    )
    .await?;
    release_if_proven(ctx, id, status, vmid, target).await?;
    Ok(true)
}

pub(crate) fn has_destroy_proof(status: &GatewayStatus, vmid: u32) -> bool {
    matches!(status.removals.get(&vmid), Some(DestroyAttempt::Succeeded(task))
        if matching_destroy(task, vmid).is_some())
}

pub(super) fn matching_destroy(task: &str, vmid: u32) -> Option<Upid> {
    let id = task.split(':').nth(6)?.parse::<u32>().ok()?;
    if id == vmid && TaskKind::of(task) == TaskKind::Destroy {
        Upid::parse(task).ok()
    } else {
        None
    }
}

/// The only path that releases or authorizes reusing a gateway VMID. A stored
/// exact OK for this destroy must precede a fresh, guarded absence check.
async fn release_if_proven(
    ctx: &GatewayCtx,
    id: Uuid,
    status: &mut GatewayStatus,
    vmid: u32,
    target: Target<'_>,
) -> Result<(), Outcome> {
    let Some(DestroyAttempt::Succeeded(task)) = status.removals.get(&vmid) else {
        return Err(awaiting_proof());
    };
    if matching_destroy(task, vmid).is_none()
        || !matches!(ctx.pve.vmid_occupancy(vmid).await, Ok(VmidOccupancy::Free))
        || !matches!(ctx.pve.find_lxc(vmid).await, Ok(None))
    {
        return Err(awaiting_proof());
    }
    if matches!(
        target,
        Target::Stale {
            defer_release: true
        }
    ) {
        return Err(named_wait(
            "S4 retaining the outgoing VMID until replacement reserves a distinct VMID",
            Duration::from_secs(5),
        ));
    }
    if matches!(target, Target::Fallback(_)) {
        // Keep the proof until create intent consumes it, even across a crash.
        return creation::confirm(&ctx.pool, id, status, vmid).await;
    }

    let mut tx = ctx.pool.begin().await.map_err(db_failed)?;
    lock_project_for_vmid(&mut tx, id)
        .await
        .map_err(Outcome::Failed)?;
    let tracked: Option<bool> = sqlx::query_scalar(
        "select coalesce(status #> array['removals', $2] = $3, false)
         from resources where id = $1 for update",
    )
    .bind(id)
    .bind(vmid.to_string())
    .bind(Json(DestroyAttempt::Succeeded(task.clone())))
    .fetch_optional(&mut *tx)
    .await
    .map_err(db_failed)?;
    if tracked != Some(true) {
        return Err(awaiting_proof());
    }
    let cleared = sqlx::query(target.clear_slot_sql())
        .bind(id)
        .bind(vmid as i32)
        .execute(&mut *tx)
        .await
        .map_err(db_failed)?;
    if cleared.rows_affected() == 0 {
        return Err(awaiting_proof());
    }
    let mut pending = status.pending_create_vmids.clone().unwrap_or_default();
    pending.retain(|&pending| pending != vmid);
    sqlx::query(
        "update resources set status = jsonb_set(
             (status - array_remove(array[
                 case when status->'fallback_vmid' = $3 then 'fallback_vmid' end,
                 case when status#>'{stale_task,vmid}' = $3 then 'stale_task' end,
                 case when status->'ct_vmid' = $3 then 'task' end
             ], null)) #- array['removals', $4] #- array['create_intent_since', $4] #- array['unproven_since', $4],
             '{pending_create_vmids}', $2) where id = $1",
    )
    .bind(id)
    .bind(Json(&pending))
    .bind(Json(vmid))
    .bind(vmid.to_string())
    .execute(&mut *tx)
    .await
    .map_err(db_failed)?;
    release_vmid_in(&mut tx, vmid as i32)
        .await
        .map_err(db_failed)?;
    tx.commit().await.map_err(db_failed)?;
    status.pending_create_vmids = Some(pending);
    status.create_intent_since.remove(&vmid);
    status.unproven_since.remove(&vmid);
    status.removals.remove(&vmid);
    if status.fallback_vmid == Some(vmid) {
        status.fallback_vmid = None;
    }
    target.set_checkpoint(status, vmid, None);
    Ok(())
}

pub(super) async fn save_attempt(
    ctx: &GatewayCtx,
    id: Uuid,
    status: &mut GatewayStatus,
    vmid: u32,
    attempt: Option<DestroyAttempt>,
) -> Result<(), Outcome> {
    sqlx::query(
        "update resources set status = case when $3::jsonb is null
             then status #- array['removals', $2]
             else jsonb_set(status - array_remove(array[
                 case when status->'ct_vmid' = $4 then 'task' end,
                 case when status#>'{stale_task,vmid}' = $4 then 'stale_task' end
             ], null), '{removals}',
                 coalesce(status->'removals', '{}'::jsonb) || jsonb_build_object($2, $3))
         end where id = $1",
    )
    .bind(id)
    .bind(vmid.to_string())
    .bind(attempt.as_ref().map(Json))
    .bind(Json(vmid))
    .execute(&ctx.pool)
    .await
    .map_err(db_failed)?;
    match attempt {
        Some(attempt) => status.removals.insert(vmid, attempt),
        None => status.removals.remove(&vmid),
    };
    Ok(())
}
