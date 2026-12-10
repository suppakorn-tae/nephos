//! Keeping a built gateway in step with its VPC (NET-11): legs follow the
//! subnets, a lost container or host is rebuilt, and a periodic check notices
//! both.

use std::time::{Duration, Instant};

use nephos_core::provider::Outcome;
use nephos_core::resource::{Phase, Resource};
use nephos_store::gateways;
use pve_client::LxcNet;
use sqlx::PgPool;
use uuid::Uuid;

use crate::provider::database_error;
use crate::stale::old_host_unreachable;
use crate::steps::{removable_state, remove_unlocked};
use crate::{GatewayCtx, GatewaySpec, GatewayStatus};

/// How often a ready gateway checks its container and legs. The engine has no
/// resync of its own, and a `Done` resource is not reconciled again until its
/// spec changes, so a ready gateway ends with this wait instead.
pub(crate) const WATCH_EVERY: Duration = Duration::from_secs(300);

/// The outcome of a reconcile that left the gateway running and up to date.
pub(crate) fn watching(r: &mut Resource<GatewaySpec, GatewayStatus>) -> Outcome {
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

/// Removes a leftover container on `old_node` before the gateway is created
/// on its new host. Wait for an unhealthy node that still holds the active ID.
pub(crate) async fn clear_leftover(
    ctx: &GatewayCtx,
    id: Uuid,
    status: &mut GatewayStatus,
    vmid: u32,
    old_node: &str,
    deadline: Instant,
) -> Result<(), Outcome> {
    if !node_is_healthy(&ctx.pool, old_node).await? {
        return Err(old_host_unreachable());
    }
    let state = removable_state(ctx, vmid).await?;
    crate::creation::confirm(&ctx.pool, id, status, vmid).await?;
    remove_unlocked(ctx, &mut status.task, vmid, &state, deadline).await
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
    if !pending {
        mark_bump(&ctx.pool, id, true).await.map_err(db_failed)?;
    }
    let changed = ctx
        .pve
        .set_lxc_nets(vmid, legs)
        .await
        .map_err(|error| crate::task::pve_call_failed("update the gateway legs", error))?;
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
    deadline: Instant,
) -> Result<(), Outcome> {
    let upid = ctx
        .pve
        .stop_lxc(vmid)
        .await
        .map_err(|error| crate::task::pve_call_failed("stop the gateway container", error))?;
    crate::task::run_task(ctx.pve.as_ref(), &mut status.task, upid, deadline).await
}

/// Whether to attempt cleanup on `node`. A node without a host row is tried
/// because there is no host health record indicating it should be skipped.
async fn node_is_healthy(pool: &PgPool, node: &str) -> Result<bool, Outcome> {
    let host: Option<Uuid> = sqlx::query_scalar("select id from hosts where pve_node = $1")
        .bind(node)
        .fetch_optional(pool)
        .await
        .map_err(|error| Outcome::Failed(database_error(error)))?;
    let Some(host) = host else {
        return Ok(true);
    };
    gateways::host_is_healthy(pool, host)
        .await
        .map_err(|error| Outcome::Failed(database_error(error)))
}
