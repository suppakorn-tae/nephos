//! Checkpoints gateway destruction and enforces the proof required for VMID reuse.

use std::time::{Duration, Instant};

use nephos_core::provider::Outcome;
use pve_client::Upid;
use sqlx::types::Json;
use uuid::Uuid;

use crate::provider::database_error;
use crate::stale::{StaleTask, node_is_healthy, old_host_unreachable};
use crate::task::{
    Completion, TaskKind, named_wait, poll_checkpoint, preflight_failed, pve_call_failed,
    send_power,
};
use crate::{GatewayCtx, GatewayStatus, creation, quarantine};

mod proof;
pub(crate) use proof::has_destroy_proof;
use proof::{advance_destroy, save_attempt};

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum DestroyAttempt {
    Submitting,
    Running(String),
    /// A retry returned a UPID while an earlier destroy request was still unaccounted for.
    RunningUnproven(String),
    Succeeded(String),
}

#[derive(Clone, Copy)]
pub(crate) enum Target<'a> {
    Stale,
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
            Self::Stale => {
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
            Self::Stale => status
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
            Self::Stale => {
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
    if !has_destroy_proof(status, vmid) {
        quarantine::observe(ctx, id, status, vmid).await?;
    }
    let mut checkpoint = if status.removals.contains_key(&vmid) {
        None
    } else {
        target.checkpoint(status, vmid)
    };
    let had_create_task = checkpoint.as_deref().is_some_and(creation::is_create_task);
    if let Some(task) = checkpoint.clone() {
        if TaskKind::of(&task) == TaskKind::Destroy {
            // A checkpoint from an earlier provider version still belongs to this VMID.
            save_attempt(ctx, id, status, vmid, Some(DestroyAttempt::Running(task))).await?;
            target.set_checkpoint(status, vmid, None);
        } else if let Ok(upid) = Upid::parse(&task) {
            if !had_create_task {
                target.check_host(ctx, upid.node()).await?;
            }
            // Wait for known create tasks, even on hosts in maintenance.
            match poll_checkpoint(ctx.pve.as_ref(), &mut checkpoint, deadline).await {
                Err(outcome) if had_create_task => return Err(s2_wait(&upid, outcome)),
                Err(outcome) => return Err(outcome),
                Ok(_) if had_create_task => {
                    creation::forget_create_task(ctx, id, status, vmid, target).await?;
                }
                Ok(Completion::Finished(_)) => target.set_checkpoint(status, vmid, None),
                Ok(Completion::Missing) => {}
            }
        } else if had_create_task {
            creation::forget_create_task(ctx, id, status, vmid, target).await?;
        } else {
            target.set_checkpoint(status, vmid, None);
        }
    }
    if advance_destroy(ctx, id, status, vmid, target).await? {
        return Ok(());
    }

    let mut node = match target {
        // Earlier reads cannot establish absence after a saved mutation task.
        Target::Fallback(node) if !had_create_task && !status.removals.contains_key(&vmid) => {
            node.map(str::to_owned)
        }
        _ => match ctx.pve.find_lxc(vmid).await {
            Ok(found) => found.map(|lxc| lxc.node),
            Err(error) => {
                return Err(preflight_failed(
                    "find the gateway container before deletion",
                    error,
                ));
            }
        },
    };
    if node.is_none() {
        node = quarantine::settle_absent(ctx, id, status, vmid, target)
            .await?
            .map(|lxc| lxc.node);
    }
    let Some(node) = node else {
        return Ok(());
    };
    target.check_host(ctx, &node).await?;
    let state =
        ctx.pve.lxc_status(vmid).await.map_err(|error| {
            preflight_failed("read the gateway container before deletion", error)
        })?;
    if let Some(lock) = &state.lock {
        return Err(named_wait(
            format!("S4 gateway container is locked ({lock})"),
            Duration::from_secs(5),
        ));
    }
    if state.power() != pve_client::PowerState::Stopped {
        let upid = send_power(
            "stop the gateway container",
            ctx.pve.prepare_lxc_stop(vmid).await,
        )
        .await?;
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
        Ok(None) => {
            return Err(named_wait(
                "R3' rechecking the gateway container before deletion",
                Duration::from_secs(5),
            ));
        }
        Err(error) => return Err(preflight_failed("check the gateway before deletion", error)),
    };
    // The guarded checks completed. An ambiguous DELETE keeps this fence.
    let retrying_unknown = status.removals.contains_key(&vmid);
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
        Some(if retrying_unknown {
            DestroyAttempt::RunningUnproven(upid.to_string())
        } else {
            DestroyAttempt::Running(upid.to_string())
        }),
    )
    .await?;
    if advance_destroy(ctx, id, status, vmid, target).await? {
        Ok(())
    } else {
        Err(awaiting_proof())
    }
}

fn s2_wait(upid: &Upid, outcome: Outcome) -> Outcome {
    match outcome {
        Outcome::Wait(_, delay) => named_wait(format!("S2 task {upid}"), delay),
        _ => named_wait(format!("S2 task {upid}"), Duration::from_secs(5)),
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
