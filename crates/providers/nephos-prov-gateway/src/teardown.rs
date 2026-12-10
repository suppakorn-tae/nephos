//! Checkpoints gateway destruction and enforces the proof required for VMID reuse.

use std::time::{Duration, Instant};

use nephos_core::provider::Outcome;
use nephos_ipam::release_vmid_in;
use pve_client::{Error as PveError, Upid, VmidOccupancy};
use sqlx::types::Json;
use uuid::Uuid;

use crate::provider::{database_error, lock_project_for_vmid};
use crate::stale::{StaleTask, node_is_healthy, old_host_unreachable};
use crate::task::{
    Completion, TaskKind, named_wait, poll_checkpoint, preflight_failed, pve_call_failed,
};
use crate::{GatewayCtx, GatewayStatus, creation, quarantine, steps};

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum DestroyAttempt {
    Submitting,
    Running(String),
    Succeeded(String),
}

#[derive(Clone, Copy)]
pub(crate) enum Target<'a> {
    Stale(&'a str),
    Active,
    Fallback(Option<&'a str>),
}

pub(crate) fn has_destroy(status: &GatewayStatus, vmid: u32) -> bool {
    status.removals.contains_key(&vmid)
        || status
            .task
            .as_deref()
            .is_some_and(|task| TaskKind::of(task) == TaskKind::Destroy)
}

pub(crate) fn fallback_pending(status: &GatewayStatus) -> bool {
    status
        .ct_vmid
        .is_some_and(|vmid| status.fallback_vmid == Some(vmid) || has_destroy(status, vmid))
}

pub(crate) async fn mark_fallback(
    db: impl sqlx::PgExecutor<'_>,
    id: Uuid,
    vmid: u32,
) -> sqlx::Result<()> {
    sqlx::query(
        "update resources set status = jsonb_set(status, '{fallback_vmid}', $2) where id = $1",
    )
    .bind(id)
    .bind(Json(vmid))
    .execute(db)
    .await
    .map(drop)
}

impl Target<'_> {
    pub(crate) fn clear_slot_sql(self) -> &'static str {
        match self {
            Self::Stale(_) => {
                "update vpc_gateways set stale_ct_vmid = null, stale_node = null
                 where id = $1 and stale_ct_vmid = $2"
            }
            _ => "update vpc_gateways set ct_vmid = null where id = $1 and ct_vmid = $2",
        }
    }

    async fn check_host(self, ctx: &GatewayCtx, node: &str) -> Result<(), Outcome> {
        let allow_unknown = matches!(self, Self::Fallback(_));
        if matches!(self, Self::Active) || node_is_healthy(&ctx.pool, node, allow_unknown).await? {
            Ok(())
        } else {
            Err(old_host_unreachable())
        }
    }

    pub(crate) fn checkpoint(self, status: &GatewayStatus, vmid: u32) -> Option<String> {
        match self {
            Self::Stale(_) => status
                .stale_task
                .as_ref()
                .filter(|task| task.vmid == vmid as i32)
                .map(|task| task.upid.clone()),
            _ => status.task.clone(),
        }
    }

    pub(crate) fn set_checkpoint(
        self,
        status: &mut GatewayStatus,
        vmid: u32,
        task: Option<String>,
    ) {
        match self {
            Self::Stale(_) => {
                status.stale_task = task.map(|upid| StaleTask {
                    vmid: vmid as i32,
                    upid,
                });
            }
            _ => status.task = task,
        }
    }
}

pub(crate) async fn remove(
    ctx: &GatewayCtx,
    id: Uuid,
    status: &mut GatewayStatus,
    vmid: u32,
    target: Target<'_>,
    deadline: Instant,
) -> Result<(), Outcome> {
    if status.removals.contains_key(&vmid) {
        return finish_destroy(ctx, id, status, vmid, target).await;
    }
    let mut checkpoint = target.checkpoint(status, vmid);
    let had_create_task = checkpoint.as_deref().is_some_and(creation::is_create_task);
    if let Some(task) = checkpoint.clone() {
        if TaskKind::of(&task) == TaskKind::Destroy {
            // A checkpoint from an earlier provider version still belongs to this VMID.
            save_attempt(ctx, id, status, vmid, Some(DestroyAttempt::Running(task))).await?;
            target.set_checkpoint(status, vmid, None);
            return finish_destroy(ctx, id, status, vmid, target).await;
        }
        let upid = Upid::parse(&task).map_err(|_| awaiting_proof())?;
        if let Err(outcome) = target.check_host(ctx, upid.node()).await {
            return Err(if had_create_task {
                s2_wait(&upid, outcome)
            } else {
                outcome
            });
        }
        // A terminal task lets teardown inspect the container. A lost create
        // checkpoint reverts to S1 and still retains the reservation.
        match poll_checkpoint(ctx.pve.as_ref(), &mut checkpoint, deadline).await {
            Err(outcome) if had_create_task => return Err(s2_wait(&upid, outcome)),
            Err(outcome) => return Err(outcome),
            Ok(_) if had_create_task => {
                creation::forget_create_task(ctx, id, status, vmid, target).await?;
            }
            Ok(Completion::Finished(_)) => target.set_checkpoint(status, vmid, None),
            Ok(Completion::Missing) => {}
        }
    }

    let mut node = match target {
        // A lookup before a create task cleared cannot establish S1 absence.
        Target::Fallback(node) if !had_create_task => node.map(str::to_owned),
        _ => match ctx.pve.find_lxc(vmid).await {
            Ok(found) => found.map(|lxc| lxc.node),
            Err(PveError::Guard(_)) => return Err(awaiting_proof()),
            Err(error) => {
                return Err(preflight_failed(
                    "find the gateway container before deletion",
                    error,
                ));
            }
        },
    };
    if node.is_none() && creation::pending(status, vmid) {
        node = quarantine::settle_absent(ctx, id, status, vmid, target)
            .await?
            .map(|lxc| lxc.node);
        if !creation::pending(status, vmid) {
            return Ok(());
        }
    }
    let Some(node) = node else {
        if let Target::Stale(node) = target {
            target.check_host(ctx, node).await?;
        }
        return Err(awaiting_proof());
    };
    target.check_host(ctx, &node).await?;
    let state = steps::removable_state(ctx, vmid).await?;
    if state.power() != pve_client::PowerState::Stopped {
        let upid = ctx
            .pve
            .stop_lxc(vmid)
            .await
            .map_err(|error| pve_call_failed("stop the gateway container", error))?;
        let mut checkpoint = upid.map(|upid| upid.to_string());
        target.set_checkpoint(status, vmid, checkpoint.clone());
        if checkpoint.is_some() {
            match poll_checkpoint(ctx.pve.as_ref(), &mut checkpoint, deadline).await? {
                Completion::Finished(None) => target.set_checkpoint(status, vmid, None),
                Completion::Finished(Some(_)) | Completion::Missing => {
                    return Err(named_wait(
                        "S4 waiting for gateway container stop",
                        Duration::from_secs(5),
                    ));
                }
            }
        }
    }

    let delete = match ctx.pve.prepare_lxc_delete(vmid).await {
        Ok(Some(delete)) => delete,
        Ok(None) | Err(PveError::Guard(_)) => {
            return Err(awaiting_proof());
        }
        Err(error) => return Err(preflight_failed("check the gateway before deletion", error)),
    };
    // The guarded checks completed. An ambiguous DELETE keeps this fence.
    save_attempt(ctx, id, status, vmid, Some(DestroyAttempt::Submitting)).await?;
    target.set_checkpoint(status, vmid, None);
    let upid = delete
        .await
        .map_err(|error| pve_call_failed("delete the gateway container", error))?;
    save_attempt(
        ctx,
        id,
        status,
        vmid,
        Some(DestroyAttempt::Running(upid.to_string())),
    )
    .await?;
    finish_destroy(ctx, id, status, vmid, target).await
}

async fn finish_destroy(
    ctx: &GatewayCtx,
    id: Uuid,
    status: &mut GatewayStatus,
    vmid: u32,
    target: Target<'_>,
) -> Result<(), Outcome> {
    if let Some(DestroyAttempt::Running(task)) = status.removals.get(&vmid) {
        let upid = matching_destroy(task, vmid).ok_or_else(awaiting_proof)?;
        target.check_host(ctx, upid.node()).await?;
        let result = ctx.pve.task_status(&upid).await.map_err(|error| {
            tracing::warn!(%error, %upid, "gateway destroy result is unavailable");
            awaiting_proof()
        })?;
        if result.status != "stopped" || result.exitstatus.is_none() {
            return Err(named_wait(
                format!("S4 destroy task {upid}"),
                Duration::from_secs(5),
            ));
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
    }
    release_if_proven(ctx, id, status, vmid, target).await
}

fn matching_destroy(task: &str, vmid: u32) -> Option<Upid> {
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
             ], null)) #- array['removals', $4] #- array['create_intent_since', $4],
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
    status.removals.remove(&vmid);
    if status.fallback_vmid == Some(vmid) {
        status.fallback_vmid = None;
    }
    target.set_checkpoint(status, vmid, None);
    Ok(())
}

async fn save_attempt(
    ctx: &GatewayCtx,
    id: Uuid,
    status: &mut GatewayStatus,
    vmid: u32,
    attempt: Option<DestroyAttempt>,
) -> Result<(), Outcome> {
    sqlx::query(
        "update resources set status = case when $3::jsonb is null
             then status #- array['removals', $2]
             else jsonb_set(status, '{removals}',
                 coalesce(status->'removals', '{}'::jsonb) || jsonb_build_object($2, $3))
         end where id = $1",
    )
    .bind(id)
    .bind(vmid.to_string())
    .bind(attempt.as_ref().map(Json))
    .execute(&ctx.pool)
    .await
    .map_err(db_failed)?;
    match attempt {
        Some(attempt) => status.removals.insert(vmid, attempt),
        None => status.removals.remove(&vmid),
    };
    Ok(())
}

fn s2_wait(upid: &Upid, outcome: Outcome) -> Outcome {
    match outcome {
        Outcome::Wait(_, delay) => named_wait(format!("S2 task {upid}"), delay),
        outcome => outcome,
    }
}

pub(crate) fn awaiting_proof() -> Outcome {
    named_wait(
        "S4 waiting to confirm gateway container removal",
        Duration::from_secs(30),
    )
}

fn db_failed(error: impl std::fmt::Display) -> Outcome {
    Outcome::Failed(database_error(error))
}
