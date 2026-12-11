//! Durable gateway create intent for VMIDs that may still be claimed by Proxmox.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use nephos_core::provider::{Outcome, UserError};
use nephos_store::gateways;
use pve_client::LxcCreate;
use sqlx::{PgConnection, PgPool, types::Json};
use uuid::Uuid;

use crate::provider::{database_error, lock_project_for_vmid};
use crate::quarantine::{self, IntentSince};
use crate::task::{
    Completion, TaskKind, named_wait, poll_checkpoint, preflight_failed, submission_wait,
    task_recovery_wait,
};
use crate::teardown::Target;
use crate::{GatewayCtx, GatewayStatus, stale, steps};

// R1 candidates have no durable state. Remember a collision only until the
// gateway can reserve a different candidate or is deleted.
static CANDIDATE_FLOORS: Mutex<BTreeMap<Uuid, i32>> = Mutex::new(BTreeMap::new());

pub(crate) fn forget_candidate(id: Uuid) {
    if let Ok(mut floors) = CANDIDATE_FLOORS.lock() {
        floors.remove(&id);
    }
}

/// Reserves a fresh VMID in the same transaction that will record create intent.
async fn reserve_vmid(
    db: &mut PgConnection,
    id: Uuid,
    host_id: Uuid,
    candidate: u32,
) -> Result<u32, Outcome> {
    let failed = |error| Outcome::Failed(database_error(error));
    if lock_project_for_vmid(db, id)
        .await
        .map_err(Outcome::Failed)?
    {
        return Err(steps::deletion_in_progress());
    }
    let unallocated: Option<bool> = sqlx::query_scalar(
        "select ct_vmid is null from vpc_gateways where id = $1 and host_id = $2 for update",
    )
    .bind(id)
    .bind(host_id)
    .fetch_optional(&mut *db)
    .await
    .map_err(failed)?;
    steps::ensure_wanted(&mut *db, id).await?;
    if unallocated != Some(true)
        || !gateways::host_is_healthy(&mut *db, host_id)
            .await
            .map_err(|error| Outcome::Failed(database_error(error)))?
    {
        return Err(Outcome::Wait(
            "gateway placement changed".into(),
            Duration::from_secs(5),
        ));
    }
    let vmid = stale::allocate_gateway_vmid(db, candidate as i32)
        .await
        .map_err(Outcome::Failed)?;
    sqlx::query("update vpc_gateways set ct_vmid = $2 where id = $1")
        .bind(id)
        .bind(vmid)
        .execute(db)
        .await
        .map_err(failed)?;
    Ok(vmid as u32)
}

pub(crate) fn is_create_task(task: &str) -> bool {
    TaskKind::of(task).can_create_container()
}

pub(crate) fn create_task(status: &GatewayStatus) -> bool {
    status.task.as_deref().is_some_and(is_create_task)
}

pub(crate) fn pending(status: &GatewayStatus, vmid: u32) -> bool {
    status
        .pending_create_vmids
        .as_ref()
        .is_some_and(|vmids| vmids.contains(&vmid))
}

/// Record intent after guarded preflight and before the POST. The worker may lose the response or
/// stop before the engine can persist the returned task.
pub(crate) async fn submit(
    ctx: &GatewayCtx,
    id: Uuid,
    host_id: Uuid,
    status: &mut GatewayStatus,
    memory_mib: u32,
    build: impl FnOnce(u32) -> LxcCreate + Send,
    deadline: Instant,
) -> Result<(u32, bool), Outcome> {
    let fresh = status.ct_vmid.is_none();
    let vmid = match status.ct_vmid {
        Some(vmid) => vmid,
        None => {
            let floor = CANDIDATE_FLOORS
                .lock()
                .map_err(|_| Outcome::Failed(database_error("gateway candidate lock poisoned")))?
                .get(&id)
                .copied()
                .unwrap_or_default();
            stale::candidate_gateway_vmid(&ctx.pool, floor)
                .await
                .map_err(Outcome::Failed)?
        }
    };
    let request = build(vmid);
    if !fresh && pending(status, vmid) {
        return Err(stale::retire_missing(ctx, id, host_id, status, vmid, deadline).await);
    }
    let post = ctx
        .pve
        .prepare_lxc_create(&request, fresh)
        .await
        .map_err(|error| preflight_failed("prepare the gateway create", error))?;
    let Some(post) = post else {
        if !fresh {
            return Ok((vmid, false));
        }
        if let Ok(mut floors) = CANDIDATE_FLOORS.lock() {
            floors.insert(id, vmid as i32 + 1);
        }
        return Err(Outcome::Wait(
            "R1 gateway VMID candidate is occupied".into(),
            Duration::from_secs(5),
        ));
    };
    if !fresh && !crate::teardown::has_destroy_proof(status, vmid) {
        return Err(stale::retire_missing(ctx, id, host_id, status, vmid, deadline).await);
    }
    let failed = |error| Outcome::Failed(database_error(error));
    let mut tx = ctx.pool.begin().await.map_err(failed)?;
    if fresh && reserve_vmid(&mut tx, id, host_id, vmid).await? != vmid {
        return Err(Outcome::Wait(
            "gateway VMID changed during create preflight".into(),
            Duration::from_secs(5),
        ));
    }
    let mut pending = status.pending_create_vmids.clone().unwrap_or_default();
    pending.push(vmid);
    let since = IntentSince(ctx.now());
    // A checkpoint for an earlier create of this VMID cannot resolve this one.
    // Preserve checkpoints for other VMIDs so they can still be cleaned up.
    let saved = sqlx::query(
        "update resources set status = jsonb_set(status - array_remove(array[
             'task',
             case when status#>'{stale_task,vmid}' = $3 then 'stale_task' end,
             case when status->'fallback_vmid' = $3 then 'fallback_vmid' end
        ], null) #- array['removals', $4] #- array['unproven_since', $4], '{pending_create_vmids}', $2)
          || jsonb_build_object('ct_vmid', $3::jsonb, 'create_intent_since',
             coalesce(status->'create_intent_since', '{}'::jsonb) || jsonb_build_object($4, $6::jsonb))
          || case when $7::jsonb is null then '{}'::jsonb
                  else jsonb_build_object('stale_task', $7::jsonb) end
         where id = $1 and deleting_at is null
           and status #> array['removals', $4] is not distinct from $5
           and not coalesce(status->'pending_create_vmids' @> jsonb_build_array($3::jsonb), false)
           and exists (select 1 from vpc_gateways where id = $1 and ct_vmid = $8 and host_id = $9)",
    )
    .bind(id)
    .bind(Json(&pending))
    .bind(Json(vmid))
    .bind(vmid.to_string())
    .bind(status.removals.get(&vmid).map(Json))
    .bind(Json(since))
    .bind(status.stale_task.as_ref().map(Json))
    .bind(vmid as i32)
    .bind(host_id)
    .execute(&mut *tx)
    .await
    .map_err(failed)?;
    if saved.rows_affected() == 0 {
        return Err(Outcome::Wait(
            "gateway deletion or removal state changed".into(),
            Duration::from_secs(5),
        ));
    }
    sqlx::query("update vpc_gateways set memory_mib = $2 where id = $1 and memory_mib is null")
        .bind(id)
        .bind(i32::try_from(memory_mib).unwrap_or(i32::MAX))
        .execute(&mut *tx)
        .await
        .map_err(failed)?;
    tx.commit().await.map_err(failed)?;
    forget_candidate(id);
    status.ct_vmid = Some(vmid);
    status.task = None;
    status.pending_create_vmids = Some(pending);
    status.create_intent_since.insert(vmid, since);
    status.unproven_since.remove(&vmid);
    status.removals.remove(&vmid);
    if status.fallback_vmid == Some(vmid) {
        status.fallback_vmid = None;
    }
    let task = post
        .await
        .map_err(|error| submission_wait("create", error))?
        .to_string();
    sqlx::query(
        "update resources set status = jsonb_set(status, '{task}', $2)
         where id = $1 and status->'ct_vmid' = $3",
    )
    .bind(id)
    .bind(Json(&task))
    .bind(Json(vmid))
    .execute(&ctx.pool)
    .await
    .map_err(failed)?;
    status.task = Some(task);
    match await_active(ctx, id, status, deadline).await? {
        Some(error) => Err(task_recovery_wait(error)),
        None => Ok((vmid, true)),
    }
}

/// Keep intent until a guarded lookup finds the container unlocked.
pub(crate) async fn await_active(
    ctx: &GatewayCtx,
    id: Uuid,
    status: &mut GatewayStatus,
    deadline: Instant,
) -> Result<Option<UserError>, Outcome> {
    let is_create = create_task(status);
    let completion = poll_checkpoint(ctx.pve.as_ref(), &mut status.task, deadline).await?;
    if let Completion::Unavailable(outcome) = completion {
        let (Some(vmid), Some(task)) = (status.ct_vmid, status.task.clone()) else {
            return Err(outcome);
        };
        if ctx
            .pve
            .find_lxc(vmid)
            .await
            .map_err(|error| {
                preflight_failed(
                    "find the gateway container after an unavailable task",
                    error,
                )
            })?
            .is_none()
        {
            quarantine::settle_absent(ctx, id, status, vmid, Target::Active, Some(&task)).await?;
        }
        return Err(named_wait(
            format!("R7 waiting for gateway task {task} or guarded absence"),
            std::time::Duration::from_secs(5),
        ));
    }
    if is_create && let Some(vmid) = status.ct_vmid {
        forget_create_task(ctx, id, status, vmid, Target::Active).await?;
    } else {
        status.task = None;
    }
    Ok(match completion {
        Completion::Finished(error) => error,
        _ => None,
    })
}

/// A terminal or lost checkpoint leaves an unresolved create intent.
pub(crate) async fn forget_create_task(
    ctx: &GatewayCtx,
    id: Uuid,
    status: &mut GatewayStatus,
    vmid: u32,
    target: Target<'_>,
) -> Result<(), Outcome> {
    let mut pending = status.pending_create_vmids.clone().unwrap_or_default();
    if !pending.contains(&vmid) {
        pending.push(vmid);
    }
    sqlx::query(
        "update resources set status = jsonb_set(status - array_remove(array[
             case when status->'ct_vmid' = $3 then 'task' end,
             case when status#>'{stale_task,vmid}' = $3 then 'stale_task' end
         ], null), '{pending_create_vmids}', $2) where id = $1",
    )
    .bind(id)
    .bind(Json(&pending))
    .bind(Json(vmid))
    .execute(&ctx.pool)
    .await
    .map_err(|error| Outcome::Failed(database_error(error)))?;
    status.pending_create_vmids = Some(pending);
    target.set_checkpoint(status, vmid, None);
    Ok(())
}

/// Confirm an unlocked container found on the selected node, or consume fallback proof.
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
        || status.unproven_since.contains_key(&vmid)
    {
        let mut pending = status.pending_create_vmids.clone().unwrap_or_default();
        pending.retain(|&pending| pending != vmid);
        sqlx::query(
            "update resources set status = jsonb_set(
                 status #- array['create_intent_since', $3] #- array['unproven_since', $3], '{pending_create_vmids}', $2)
             where id = $1",
        )
        .bind(id)
        .bind(Json(&pending))
        .bind(vmid.to_string())
        .execute(pool)
        .await
        .map_err(|error| Outcome::Failed(database_error(error)))?;
        status.pending_create_vmids = Some(pending);
        status.create_intent_since.remove(&vmid);
        status.unproven_since.remove(&vmid);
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
    status.create_intent_since = saved.create_intent_since;
    status.unproven_since = saved.unproven_since;
    status.removals = saved.removals;
    status.fallback_vmid = saved.fallback_vmid;
    Ok(())
}
