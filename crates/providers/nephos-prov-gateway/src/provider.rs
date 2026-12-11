//! Gateway lifecycle, placement and VMID allocation.

use std::fmt::Display;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use nephos_core::provider::{Outcome, Provider, UserError, ValidationFailure};
use nephos_core::resource::{Phase, Resource};
use nephos_store::gateways;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::stale::{self, CleanupMode};
use crate::task::{TASK_BUDGET, TaskKind, await_task, task_recovery_wait};
use crate::teardown::{self, Target};
use crate::{GatewayCtx, GatewayProvider, GatewaySpec, GatewayStatus};
use crate::{creation, quarantine, steps};

#[async_trait]
impl Provider for GatewayProvider {
    const KIND: &'static str = "gateway";
    type Spec = GatewaySpec;
    type Status = GatewayStatus;
    type Ctx = GatewayCtx;

    async fn validate(
        &self,
        _ctx: &GatewayCtx,
        _new: &GatewaySpec,
        _old: Option<&GatewaySpec>,
    ) -> Result<(), ValidationFailure> {
        Ok(())
    }

    async fn reconcile(
        &self,
        ctx: &GatewayCtx,
        r: &mut Resource<GatewaySpec, GatewayStatus>,
    ) -> Outcome {
        let deadline = Instant::now() + TASK_BUDGET;
        let id = r.id.as_uuid();
        let (placement, stale_vmid) = match place(&ctx.pool, id, &mut r.status).await {
            Ok(placement) => placement,
            Err(error) => return Outcome::Failed(error),
        };
        if matches!(placement, Placement::Deleting) {
            return steps::deletion_in_progress();
        }
        if let Err(outcome) = quarantine::observe_loaded(ctx, id, &mut r.status, stale_vmid).await {
            return outcome;
        }
        r.phase = Phase::Provisioning;
        r.clear_error();

        // Older snapshots saved downloads in the active container's task slot.
        if r.status.task.as_deref().map(TaskKind::of) == Some(TaskKind::Download) {
            r.status.template_task = r.status.task.take();
        }
        let stale_unchecked = if stale_vmid.is_some_and(|vmid| {
            r.status.removals.contains_key(&vmid)
                || r.status
                    .stale_task
                    .as_ref()
                    .is_some_and(|task| task.vmid == vmid as i32)
        }) {
            stale::watch(ctx, id, &mut r.status).await;
            false
        } else {
            stale_vmid.is_some()
        };
        let fallback = r.status.ct_vmid.filter(|&vmid| {
            teardown::has_destroy(&r.status, vmid)
                || (r.status.fallback_vmid == Some(vmid) && r.status.task.is_some())
        });
        let active = if let Some(vmid) = fallback {
            crate::follow::clear_leftover(ctx, id, &mut r.status, vmid, None, deadline).await
        } else {
            await_provisioning(ctx, r, deadline).await
        };
        if fallback.is_none()
            && let Err(outcome) = active
        {
            if stale_unchecked {
                stale::watch(ctx, id, &mut r.status).await;
            }
            return outcome;
        }

        let template_result =
            await_task(ctx.pve.as_ref(), &mut r.status.template_task, deadline).await;
        let ready = match placement {
            Placement::Placed(node, host_id) => match template_result {
                Ok(None) => crate::follow::ensure_template(ctx, &mut r.status, &node)
                    .await
                    .map(|()| (node, host_id)),
                Ok(Some(error)) => Err(Outcome::Failed(error)),
                Err(outcome) => Err(outcome),
            },
            Placement::NoHealthyHost(mem) => Err(Outcome::Wait(
                format!("no host has {mem} MiB free for a gateway").into(),
                Duration::from_secs(30),
            )),
            Placement::Deleting => return steps::deletion_in_progress(),
        };
        let inspect_blocked = active.is_ok();
        match active.and(ready) {
            Ok((node, host_id)) => {
                let watch_stale = stale_unchecked
                    || (r.status.ct_vmid.is_none()
                        && stale_vmid
                            .is_some_and(|vmid| teardown::has_destroy_proof(&r.status, vmid)));
                steps::provision(ctx, r, &node, host_id, watch_stale, deadline).await
            }
            Err(outcome) => {
                if stale_unchecked {
                    stale::watch(ctx, id, &mut r.status).await;
                }
                if inspect_blocked {
                    quarantine::settle_blocked(ctx, r, outcome).await
                } else {
                    outcome
                }
            }
        }
    }

    async fn delete(
        &self,
        ctx: &GatewayCtx,
        r: &mut Resource<GatewaySpec, GatewayStatus>,
    ) -> Outcome {
        let deadline = Instant::now() + TASK_BUDGET;
        let id = r.id.as_uuid();
        // Persist the marker before touching Proxmox: a concurrent reconcile
        // then stops before it creates or starts the container again.
        if let Err(error) = mark_deleting(&ctx.pool, id).await {
            return Outcome::Failed(error);
        }
        creation::forget_candidate(id);
        match steps::reconcile_running(&ctx.pool, id, r.parent_id.map(|p| p.as_uuid())).await {
            Ok(false) => {}
            Ok(true) => {
                return crate::task::named_wait(
                    "R1/R3 gateway reconcile still running",
                    Duration::from_secs(5),
                );
            }
            Err(error) => return Outcome::Failed(error),
        }
        // Wait out any placement transaction that crossed the marker check.
        // Reading the locked row now prevents using a VMID moved to the stale slot.
        let placed: Option<PlacementRow> = match sqlx::query_as(
            "select ct_vmid, host_id, stale_ct_vmid from vpc_gateways where id = $1 for update",
        )
        .bind(id)
        .fetch_optional(&ctx.pool)
        .await
        {
            Ok(placed) => placed,
            Err(error) => return Outcome::Failed(database_error(error)),
        };
        if let Err(outcome) = creation::reload(&ctx.pool, id, &mut r.status).await {
            return outcome;
        }
        let active_vmid = placed.and_then(|(vmid, _, _)| vmid);
        stale::transfer_task(&mut r.status, placed.and_then(|(_, _, stale)| stale));
        if r.status.ct_vmid != active_vmid.map(|vmid| vmid as u32)
            || r.status.task.as_deref().map(TaskKind::of) == Some(TaskKind::Download)
        {
            r.status.task = None;
        }
        r.status.ct_vmid = active_vmid.map(|vmid| vmid as u32);
        if let Some(vmid) = r.status.ct_vmid
            && (creation::pending(&r.status, vmid) || !teardown::has_destroy_proof(&r.status, vmid))
            && let Err(outcome) = crate::quarantine::observe(ctx, id, &mut r.status, vmid).await
        {
            return outcome;
        }
        if let Err(outcome) =
            stale::clean_stale(ctx, id, &mut r.status, deadline, CleanupMode::Delete).await
        {
            return container_delete_wait(outcome);
        }
        if let Some(vmid) = active_vmid
            && let Err(outcome) = teardown::remove(
                ctx,
                id,
                &mut r.status,
                vmid as u32,
                Target::Active,
                deadline,
            )
            .await
        {
            return container_delete_wait(outcome);
        }
        r.status.task = None;
        r.status.template_task = None;
        r.status.ct_vmid = None;
        if let Some((_, Some(host_id), _)) = placed
            && let Err(error) = gateways::bump_host_config(&ctx.pool, host_id).await
        {
            return Outcome::Failed(database_error(error));
        }
        Outcome::Done
    }
}

fn container_delete_wait(outcome: Outcome) -> Outcome {
    if let Outcome::Wait(reason, delay) = &outcome {
        let reason = reason.as_str();
        if !["R3' ", "R4' ", "R7 ", "S2 ", "S4 "]
            .iter()
            .any(|prefix| reason.starts_with(prefix))
        {
            return crate::task::named_wait(format!("S4 {reason}"), *delay);
        }
    }
    outcome
}

async fn await_provisioning(
    ctx: &GatewayCtx,
    r: &mut Resource<GatewaySpec, GatewayStatus>,
    deadline: Instant,
) -> Result<(), Outcome> {
    match creation::await_active(ctx, r.id.as_uuid(), &mut r.status, deadline).await? {
        Some(error) => Err(task_recovery_wait(error)),
        None => Ok(()),
    }
}

enum Placement {
    Deleting,
    NoHealthyHost(u32),
    Placed(String, Uuid),
}

type PlacementRow = (Option<i32>, Option<Uuid>, Option<i32>);

async fn place(
    pool: &PgPool,
    id: Uuid,
    status: &mut GatewayStatus,
) -> Result<(Placement, Option<u32>), UserError> {
    let need_memory_mib = nephos_store::gateway_memory_mib(pool)
        .await
        .map_err(database_error)?;
    let overhead_mib = nephos_store::vm_memory_overhead_mib(pool)
        .await
        .map_err(database_error)?;
    let mut tx = pool.begin().await.map_err(database_error)?;
    if lock_project_for_vmid(&mut tx, id).await? {
        tx.commit().await.map_err(database_error)?;
        return Ok((Placement::Deleting, None));
    }

    // Serialize allocation and placement for this gateway. Do not hold this
    // lock while calling Proxmox.
    let (mut vmid, host_id, mut stale_vmid): PlacementRow = sqlx::query_as(
        "select ct_vmid, host_id, stale_ct_vmid from vpc_gateways where id = $1 for update",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await
    .map_err(database_error)?;

    // Read the resource in a fresh snapshot after taking the subtype lock.
    // A concurrent recursive delete can commit its marker while we wait for it.
    let deleting: bool =
        sqlx::query_scalar("select deleting_at is not null from resources where id = $1")
            .bind(id)
            .fetch_one(&mut *tx)
            .await
            .map_err(database_error)?;
    if deleting {
        tx.commit().await.map_err(database_error)?;
        return Ok((Placement::Deleting, None));
    }

    let (placed, reassigned) = if let Some(host_id) = host_id
        && gateways::host_is_healthy(&mut *tx, host_id)
            .await
            .map_err(database_error)?
    {
        let node: String = sqlx::query_scalar("select pve_node from hosts where id = $1")
            .bind(host_id)
            .fetch_one(&mut *tx)
            .await
            .map_err(database_error)?;
        (Some((node, host_id)), false)
    } else if let Some((picked_host, node)) =
        gateways::pick_host(&mut *tx, need_memory_mib, overhead_mib)
            .await
            .map_err(database_error)?
    {
        let change = sqlx::query(
            "update vpc_gateways set host_id = $2 where id = $1 and host_id is distinct from $2",
        )
        .bind(id)
        .bind(picked_host)
        .execute(&mut *tx)
        .await
        .map_err(database_error)?;
        let reassigned = change.rows_affected() > 0;
        if let Some(old_host) = host_id
            && let Some(old_vmid) = vmid
            && reassigned
        {
            if stale::retire_active_vmid(&mut tx, id, old_host, old_vmid as u32).await? {
                (vmid, stale_vmid) = (None, Some(old_vmid));
            } else {
                teardown::mark_fallback(&mut *tx, id, old_vmid as u32)
                    .await
                    .map_err(database_error)?;
                status.fallback_vmid = Some(old_vmid as u32);
            }
        }
        (Some((node, picked_host)), reassigned)
    } else {
        (None, false)
    };

    tx.commit().await.map_err(database_error)?;
    stale::transfer_task(status, stale_vmid);
    let previous_vmid = status.ct_vmid;
    status.ct_vmid = vmid.map(|vmid| vmid as u32);
    if let Some((node, _)) = &placed
        && (reassigned || status.node.as_ref() != Some(node) || previous_vmid != status.ct_vmid)
    {
        // Reset the node-local state even when replaying a committed move.
        status.node = Some(node.clone());
        status.template = None;
        status.template_task = None;
        if previous_vmid != status.ct_vmid
            || status.task.as_deref().map(TaskKind::of) == Some(TaskKind::Download)
        {
            status.task = None;
        }
        status.config_bumped_generation = None;
        status.created = false;
    }
    Ok((
        placed.map_or(
            Placement::NoHealthyHost(need_memory_mib),
            |(node, host_id)| Placement::Placed(node, host_id),
        ),
        stale_vmid.map(|vmid| vmid as u32),
    ))
}

/// Persists the deletion marker before waiting for placement to settle.
async fn mark_deleting(pool: &PgPool, id: Uuid) -> Result<(), UserError> {
    sqlx::query(
        "update resources set phase = 'deleting', deleting_at = now(), updated_at = now()
         where id = $1 and deleting_at is null",
    )
    .bind(id)
    .execute(pool)
    .await
    .map(drop)
    .map_err(database_error)
}

pub(crate) async fn lock_project_for_vmid(
    conn: &mut PgConnection,
    id: Uuid,
) -> Result<bool, UserError> {
    // A shared lock on the project row: the cascade locks it for update
    // before it collects VMIDs, so a reservation or release commits before
    // the cascade looks, or after it. Says whether the project is deleting:
    // a deleting project must not reserve a VMID.
    let deleting: Option<bool> = sqlx::query_scalar(
        "select p.deleting_at is not null
         from projects p join resources r on r.project_id = p.id
         where r.id = $1 for share of p",
    )
    .bind(id)
    .fetch_optional(conn)
    .await
    .map_err(database_error)?;
    // If the gateway row is already gone, deletion can complete as a no-op.
    Ok(deleting.unwrap_or(false))
}

pub(crate) fn database_error(error: impl Display) -> UserError {
    tracing::warn!(%error, "gateway database operation failed");
    UserError::new(
        "could not update the gateway allocation",
        Some("check database connectivity and retry".into()),
    )
}
