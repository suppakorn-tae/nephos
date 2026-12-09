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
use crate::steps::remove_found;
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
/// on its new host. When the old host is unhealthy, its node is not touched:
/// the leftover is removed by a later reconcile once the host is back.
pub(crate) async fn clear_leftover(
    ctx: &GatewayCtx,
    status: &mut GatewayStatus,
    vmid: u32,
    old_node: &str,
    deadline: Instant,
) -> Result<(), Outcome> {
    if !node_is_healthy(&ctx.pool, old_node).await? {
        tracing::warn!(%old_node, vmid, "old gateway host unhealthy, leaving its container");
        return Ok(());
    }
    match remove_found(ctx, status, vmid, deadline).await {
        Err(Outcome::Failed(error)) => {
            tracing::warn!(reason = %error.reason, %old_node, "old gateway host unreachable");
            Err(Outcome::Wait(
                "old gateway host unreachable".into(),
                Duration::from_secs(30),
            ))
        }
        other => other,
    }
}

/// Points the running container's legs at the VPC's live subnets. Bumps the
/// host config when they changed, so the agent rewrites dnsmasq.
pub(crate) async fn sync_legs(
    ctx: &GatewayCtx,
    vmid: u32,
    host_id: Uuid,
    legs: &[LxcNet],
) -> Result<(), Outcome> {
    let changed = ctx
        .pve
        .set_lxc_nets(vmid, legs)
        .await
        .map_err(|error| crate::task::pve_call_failed("update the gateway legs", error))?;
    if changed {
        gateways::bump_host_config(&ctx.pool, host_id)
            .await
            .map_err(|error| Outcome::Failed(database_error(error)))?;
    }
    Ok(())
}

/// Whether the host behind Proxmox node `node` still qualifies for gateways.
/// A node without a host row is not one Nephos can reach.
async fn node_is_healthy(pool: &PgPool, node: &str) -> Result<bool, Outcome> {
    let host: Option<Uuid> = sqlx::query_scalar("select id from hosts where pve_node = $1")
        .bind(node)
        .fetch_optional(pool)
        .await
        .map_err(|error| Outcome::Failed(database_error(error)))?;
    let Some(host) = host else {
        return Ok(false);
    };
    gateways::host_is_healthy(pool, host)
        .await
        .map_err(|error| Outcome::Failed(database_error(error)))
}
