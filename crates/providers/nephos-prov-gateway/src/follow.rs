//! Keeping a built gateway in step with its VPC (NET-11): legs follow the
//! subnets, a lost container or host is rebuilt, and a periodic check notices
//! both.

use std::time::{Duration, Instant};

use nephos_core::provider::Outcome;
use nephos_core::resource::{Phase, Resource};
use nephos_store::gateways;
use pve_client::LxcNet;
use uuid::Uuid;

use crate::provider::database_error;
use crate::task::{TaskKind, pve_error, task_wait, transient_pve_error};
use crate::teardown::{self, Target};
use crate::{GatewayCtx, GatewaySpec, GatewayStatus, TEMPLATE_PREFIX, TEMPLATE_STORAGE};

pub(crate) async fn ensure_template(
    ctx: &GatewayCtx,
    status: &mut GatewayStatus,
    node: &str,
) -> Result<(), Outcome> {
    if status.template.is_none() {
        status.template = Some(newest_appliance(ctx, status, node).await?);
    }
    Ok(())
}

/// The volume ID of the newest gateway appliance on `node`. While it is still
/// downloading, remembers the task and waits.
pub(crate) async fn newest_appliance(
    ctx: &GatewayCtx,
    status: &mut GatewayStatus,
    node: &str,
) -> Result<String, Outcome> {
    match ctx
        .pve
        .ensure_appliance(node, TEMPLATE_STORAGE, TEMPLATE_PREFIX)
        .await
    {
        Ok((_, Some(upid))) => {
            status.template_task = Some(upid.to_string());
            Err(task_wait(TaskKind::Download))
        }
        Ok((volid, None)) => Ok(volid),
        Err(error) if transient_pve_error(&error) => {
            tracing::warn!(%error, %node, "temporarily unable to ensure gateway template");
            Err(Outcome::Wait(
                "waiting for Proxmox appliance storage".into(),
                Duration::from_secs(30),
            ))
        }
        Err(error) => Err(Outcome::Failed(pve_error(
            "could not ensure the gateway template",
            error,
        ))),
    }
}

/// How often a ready gateway checks its container and legs. The engine has no
/// resync of its own, and a `Done` resource is not reconciled again until its
/// spec changes, so a ready gateway ends with this wait instead.
pub(crate) const WATCH_EVERY: Duration = Duration::from_secs(300);

/// The outcome of a reconcile that left the gateway running and up to date.
/// It is also where a rebuild request is answered: the container now runs and
/// is configured, so it is built for every request seen so far (UPD-07).
pub(crate) fn watching(r: &mut Resource<GatewaySpec, GatewayStatus>) -> Outcome {
    r.status.rebuilt = r.status.rebuilt.max(r.spec.rebuild);
    r.phase = Phase::Ready;
    Outcome::Wait("watching".into(), WATCH_EVERY)
}

/// A container that was created but is no longer found: forget it was built,
/// so the caller creates it again, and tell the host agent again about it.
pub(crate) fn note_missing(status: &mut GatewayStatus) {
    if status.created {
        tracing::warn!("gateway container missing, rebuilding");
        status.created = false;
        status.config_bumped_generation = None;
    }
}

/// Proves the old placement gone before reusing its VMID on the selected host.
pub(crate) async fn clear_leftover(
    ctx: &GatewayCtx,
    id: Uuid,
    status: &mut GatewayStatus,
    vmid: u32,
    old_node: Option<&str>,
    deadline: Instant,
) -> Result<(), Outcome> {
    if status.fallback_vmid != Some(vmid) {
        teardown::mark_fallback(&ctx.pool, id, vmid)
            .await
            .map_err(db_failed)?;
        status.fallback_vmid = Some(vmid);
    }
    teardown::remove(ctx, id, status, vmid, Target::Fallback(old_node), deadline).await
}

/// Points the container's legs at the VPC's live subnets and bumps the host
/// config when they changed, so the agent rewrites dnsmasq.
///
/// The bump is recorded as pending in Postgres before Proxmox is asked, and
/// cleared in the transaction that bumps. A worker that dies in between leaves
/// the mark, and the next run bumps even though Proxmox already has the legs.
pub(crate) async fn sync_legs(
    ctx: &GatewayCtx,
    id: Uuid,
    vmid: u32,
    host_id: Uuid,
    legs: &[LxcNet],
) -> Result<(), Outcome> {
    let pending: bool =
        sqlx::query_scalar("select config_bump_pending from vpc_gateways where id = $1")
            .bind(id)
            .fetch_one(&ctx.pool)
            .await
            .map_err(db_failed)?;
    let prepared = ctx
        .pve
        .prepare_lxc_nets(vmid, legs)
        .await
        .map_err(|error| crate::task::preflight_failed("read the gateway legs", error))?;
    let changed = prepared.is_some();
    if let Some(send) = prepared {
        if !pending {
            mark_bump(&ctx.pool, id, true).await.map_err(db_failed)?;
        }
        send.await
            .map_err(|error| crate::task::pve_call_failed("update the gateway legs", error))?;
    }
    let mut tx = ctx.pool.begin().await.map_err(db_failed)?;
    if pending || changed {
        gateways::bump_host_config(&mut *tx, host_id)
            .await
            .map_err(db_failed)?;
    }
    mark_bump(&mut *tx, id, false).await.map_err(db_failed)?;
    tx.commit().await.map_err(db_failed)
}

fn db_failed(error: impl std::fmt::Display) -> Outcome {
    Outcome::Failed(database_error(error))
}

async fn mark_bump(
    db: impl sqlx::PgExecutor<'_>,
    id: Uuid,
    pending: bool,
) -> Result<(), sqlx::Error> {
    sqlx::query("update vpc_gateways set config_bump_pending = $2 where id = $1")
        .bind(id)
        .bind(pending)
        .execute(db)
        .await
        .map(drop)
}

/// Stops a running container whose last leg was just removed. Proxmox can
/// leave the removal of a live interface pending until the container stops.
/// It stays stopped until a subnet returns, and the start step brings it back.
pub(crate) async fn stop_without_subnets(
    ctx: &GatewayCtx,
    status: &mut GatewayStatus,
    vmid: u32,
    node: &str,
    deadline: Instant,
) -> Result<(), Outcome> {
    let upid =
        crate::task::send_power("stop", ctx.pve.prepare_lxc_stop_on(vmid, node).await).await?;
    crate::task::run_task(ctx.pve.as_ref(), &mut status.task, upid, deadline).await
}
