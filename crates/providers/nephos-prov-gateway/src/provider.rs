//! Gateway reconciliation: allocate, place, prepare the node-local template,
//! then run the container steps; delete removes the container first.

use std::fmt::Display;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use nephos_core::provider::{Outcome, Provider, UserError, ValidationFailure};
use nephos_core::resource::{Phase, Resource};
use nephos_ipam::{DEFAULT_VMID_MIN, VmidPurpose, allocate_vmid_in, release_vmid_in};
use nephos_store::gateways;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::stale::{self, CleanupMode};
use crate::steps;
use crate::task::{TASK_BUDGET, TaskKind, await_task, pve_error, task_wait, transient_pve_error};
use crate::{
    GatewayCtx, GatewayProvider, GatewaySpec, GatewayStatus, TEMPLATE_PREFIX, TEMPLATE_STORAGE,
};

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
        let placement = match allocate_and_place(&ctx.pool, r.id.as_uuid(), &mut r.status).await {
            Ok(placement) => placement,
            Err(error) => return Outcome::Failed(error),
        };
        r.phase = Phase::Provisioning;
        r.clear_error();
        let (node, host_id) = match placement {
            Placement::Placed(node, host_id) => (node, host_id),
            Placement::NoHealthyHost(mem) => {
                return Outcome::Wait(
                    format!("no host has {mem} MiB free for a gateway").into(),
                    Duration::from_secs(30),
                );
            }
            Placement::Deleting => {
                return Outcome::Wait(
                    "gateway deletion is in progress".into(),
                    Duration::from_secs(5),
                );
            }
        };

        match await_task(ctx.pve.as_ref(), &mut r.status.task, deadline).await {
            Ok(None) => {}
            Ok(Some(error)) => return Outcome::Failed(error),
            Err(outcome) => return outcome,
        }

        if r.status.template.is_none() {
            match ctx
                .pve
                .ensure_appliance(&node, TEMPLATE_STORAGE, TEMPLATE_PREFIX)
                .await
            {
                Ok((_, Some(upid))) => {
                    r.status.task = Some(upid.to_string());
                    return task_wait(TaskKind::Download);
                }
                Ok((volid, None)) => r.status.template = Some(volid),
                Err(error) if transient_pve_error(&error) => {
                    tracing::warn!(%error, %node, "temporarily unable to ensure gateway template");
                    return Outcome::Wait(
                        "waiting for Proxmox appliance storage".into(),
                        Duration::from_secs(30),
                    );
                }
                Err(error) => {
                    return Outcome::Failed(pve_error(
                        "could not ensure the gateway template",
                        error,
                    ));
                }
            }
        }

        if let Err(outcome) = stale::clean_stale(
            ctx,
            r.id.as_uuid(),
            &mut r.status,
            deadline,
            CleanupMode::Reconcile,
        )
        .await
        {
            return outcome;
        }
        steps::provision(ctx, r, &node, host_id, deadline).await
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
        match steps::reconcile_running(&ctx.pool, id, r.parent_id.map(|p| p.as_uuid())).await {
            Ok(false) => {}
            Ok(true) => {
                return Outcome::Wait(
                    "gateway reconcile still running".into(),
                    Duration::from_secs(5),
                );
            }
            Err(error) => return Outcome::Failed(error),
        }
        // Wait out any placement transaction that crossed the marker check.
        // Reading the locked row now prevents using a VMID moved to the stale slot.
        let placed: Option<(Option<i32>, Option<Uuid>)> = match sqlx::query_as(
            "select ct_vmid, host_id from vpc_gateways where id = $1 for update",
        )
        .bind(id)
        .fetch_optional(&ctx.pool)
        .await
        {
            Ok(placed) => placed,
            Err(error) => return Outcome::Failed(database_error(error)),
        };
        // A template download needs no waiting once the gateway goes.
        if r.status.task.as_deref().map(TaskKind::of) == Some(TaskKind::Download) {
            r.status.task = None;
        }
        // Only a placed gateway can have a container. Use the stored VMID,
        // never the status copy: a released number may belong to another.
        let active_vmid = placed.and_then(|(vmid, host)| host.and(vmid));
        if active_vmid.is_some() {
            let removal = r.status.task.as_deref().is_some_and(steps::is_removal);
            match await_task(ctx.pve.as_ref(), &mut r.status.task, deadline).await {
                Ok(Some(error)) if removal => return Outcome::Failed(error),
                // A failed create or start leaves nothing to wait for.
                Ok(_) => {}
                Err(outcome) => return outcome,
            }
        }
        if let Err(outcome) =
            stale::clean_stale(ctx, id, &mut r.status, deadline, CleanupMode::Delete).await
        {
            return outcome;
        }
        if let Some(vmid) = active_vmid
            && let Err(outcome) =
                steps::remove_container(ctx, &mut r.status, vmid as u32, deadline).await
        {
            return outcome;
        }
        r.status.task = None;
        if let Err(error) = mark_deleting_and_release_vmid(&ctx.pool, id).await {
            return Outcome::Failed(error);
        }
        r.status.ct_vmid = None;
        if let Some((_, Some(host_id))) = placed
            && let Err(error) = gateways::bump_host_config(&ctx.pool, host_id).await
        {
            return Outcome::Failed(database_error(error));
        }
        Outcome::Done
    }
}

enum Placement {
    Deleting,
    NoHealthyHost(u32),
    Placed(String, Uuid),
}

async fn allocate_and_place(
    pool: &PgPool,
    id: Uuid,
    status: &mut GatewayStatus,
) -> Result<Placement, UserError> {
    let need_memory_mib = nephos_store::gateway_memory_mib(pool)
        .await
        .map_err(database_error)?;
    let overhead_mib = nephos_store::vm_memory_overhead_mib(pool)
        .await
        .map_err(database_error)?;
    let mut tx = pool.begin().await.map_err(database_error)?;
    if lock_project_for_vmid(&mut tx, id).await? {
        tx.commit().await.map_err(database_error)?;
        return Ok(Placement::Deleting);
    }

    // Serialize allocation and placement for this gateway. Do not hold this
    // lock while calling Proxmox.
    let (ct_vmid, host_id): (Option<i32>, Option<Uuid>) =
        sqlx::query_as("select ct_vmid, host_id from vpc_gateways where id = $1 for update")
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
        return Ok(Placement::Deleting);
    }

    let mut vmid = if let Some(vmid) = ct_vmid {
        vmid
    } else {
        let vmid = allocate_gateway_vmid(&mut tx).await?;
        sqlx::query("update vpc_gateways set ct_vmid = $2 where id = $1 and ct_vmid is null")
            .bind(id)
            .bind(vmid)
            .execute(&mut *tx)
            .await
            .map_err(database_error)?;
        vmid
    };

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
            && reassigned
        {
            vmid = stale::reserve_move_vmid(&mut tx, id, old_host, vmid).await?;
        }
        (Some((node, picked_host)), reassigned)
    } else {
        (None, false)
    };

    tx.commit().await.map_err(database_error)?;
    let previous_vmid = status.ct_vmid.replace(vmid as u32);
    if let Some((node, _)) = &placed
        && (reassigned || status.node.as_ref() != Some(node) || previous_vmid != status.ct_vmid)
    {
        // The database may already record a move whose status has not yet
        // been checkpointed. The old node's template and task are unusable,
        // and the new host's agent has yet to hear about the gateway.
        status.node = Some(node.clone());
        status.template = None;
        status.task = None;
        status.config_bumped_generation = None;
        status.created = false;
    }
    Ok(placed.map_or(
        Placement::NoHealthyHost(need_memory_mib),
        |(node, host_id)| Placement::Placed(node, host_id),
    ))
}

pub(crate) async fn allocate_gateway_vmid(conn: &mut PgConnection) -> Result<i32, UserError> {
    let min: Option<i32> =
        sqlx::query_scalar("select vmid_min from proxmox_connections order by id limit 1")
            .fetch_optional(&mut *conn)
            .await
            .map_err(database_error)?;
    allocate_vmid_in(
        conn,
        VmidPurpose::Gateway,
        min.unwrap_or(DEFAULT_VMID_MIN).max(DEFAULT_VMID_MIN),
    )
    .await
    .map_err(database_error)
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

/// Releases the gateway's VMID, also in a deleting project: the project's
/// resources are deleted through their providers before its finalize job runs
/// the row cascade, so the cascade waits for this delete, never the reverse.
async fn mark_deleting_and_release_vmid(pool: &PgPool, id: Uuid) -> Result<(), UserError> {
    let mut tx = pool.begin().await.map_err(database_error)?;
    // Only for the lock order (project, then gateway rows), the same as
    // allocation and the cascade take, so a cascade that still runs, for
    // whatever reason, serializes with this release.
    lock_project_for_vmid(&mut tx, id).await?;

    // Recursive deletion may only mark the engine's in-memory resource.
    // Persist the marker with the release, locking the resource before its
    // subtype to follow the order used when the rows are deleted.
    sqlx::query(
        "update resources set phase = 'deleting', deleting_at = now(), updated_at = now()
         where id = $1 and deleting_at is null",
    )
    .bind(id)
    .execute(&mut *tx)
    .await
    .map_err(database_error)?;
    let vmid: Option<Option<i32>> =
        sqlx::query_scalar("select ct_vmid from vpc_gateways where id = $1 for update")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(database_error)?;
    if let Some(Some(vmid)) = vmid {
        // Clear the foreign key before removing the allocation.
        sqlx::query("update vpc_gateways set ct_vmid = null where id = $1")
            .bind(id)
            .execute(&mut *tx)
            .await
            .map_err(database_error)?;
        release_vmid_in(&mut tx, vmid)
            .await
            .map_err(database_error)?;
    }
    tx.commit().await.map_err(database_error)?;
    Ok(())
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
