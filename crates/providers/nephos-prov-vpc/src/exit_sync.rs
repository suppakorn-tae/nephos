//! Keeps the exit nodes of a ready VPC's zone in step with the host inventory
//! (NET-04, NET-12, #1025): a host added, removed or re-prioritised changes
//! the zone in place, then one SDN apply makes it live.

use std::time::Duration;

use nephos_core::provider::{Outcome, UserError, WaitReason};
use nephos_core::resource::Resource;
use pve_client::ZoneUpdate;
use tracing::{info, warn};

use crate::exit_nodes::{self, ExitNodes};
use crate::sdn::zone_spec;
use crate::{VpcCtx, VpcSpec, VpcStatus};

/// How long to wait before looking at the apply or the zone again.
const RETRY: Duration = Duration::from_secs(5);

fn wait(reason: impl Into<String>) -> Option<Outcome> {
    Some(Outcome::Wait(WaitReason::new(reason), RETRY))
}

/// One idempotent step for a VPC whose zone is applied (ARC-03). `None`: the
/// zone already matches the inventory (or must be left alone), carry on.
/// `Some`: stop here and return it (waiting for the apply, or failed).
///
/// - A ticket taken earlier is waited out first, so one change is applied
///   before the next is compared.
/// - The exit nodes are derived from the hosts ([`ExitNodes::update_for`]).
///   Without a healthy exit host, or with no database to read them from,
///   the zone is never touched.
/// - A zone that differs is changed in place (`PveClient::update_zone` sends
///   only `exitnodes` and `exitnodes-primary`), then an SDN apply ticket is
///   taken and kept in `status.apply_ticket`. The zone then equals the
///   inventory, so a repeated call sends nothing and takes no second ticket.
pub(crate) async fn sync(ctx: &VpcCtx, r: &mut Resource<VpcSpec, VpcStatus>) -> Option<Outcome> {
    let pool = ctx.pool.as_ref()?;
    let (Some(zone_id), Some(vni)) = (r.status.sdn_zone.clone(), r.status.vrf_vni) else {
        return None;
    };
    if let Some(ticket) = r.status.apply_ticket {
        match nephos_store::sdn_apply::progress(pool).await {
            Ok((applied, _)) if applied >= ticket => {}
            Ok((_, err)) => {
                return wait(
                    err.map(|e| format!("sdn apply failed, retrying: {e}"))
                        .unwrap_or_else(|| "sdn apply".to_owned()),
                );
            }
            Err(e) => {
                warn!("failed to read SDN apply progress: {e}");
                return wait("sdn apply");
            }
        }
    }
    let hosts = match exit_nodes::hosts(pool).await {
        Ok(hosts) => hosts,
        Err(e) => {
            // The zone works as it is: leave it and look again at the next reconcile.
            warn!("failed to read the host inventory for the exit nodes: {e}");
            return None;
        }
    };
    let zone = match ctx.sdn.list_zones().await {
        Ok(zones) => zones.into_iter().find(|z| z.id == zone_id)?,
        Err(e) => {
            return Some(Outcome::Failed(UserError::new(
                format!("failed to list SDN zones: {e}"),
                Some("check Proxmox connectivity".to_owned()),
            )));
        }
    };
    let desired = ExitNodes::update_for(&hosts, &zone).filter(|d| d.differs_from(&zone))?;
    let spec = zone_spec(&ctx.evpn_controller, zone_id.clone(), vni as u32, desired);
    match ctx.sdn.update_zone(&spec).await {
        Ok(ZoneUpdate::Changed) => {}
        Ok(ZoneUpdate::Unchanged | ZoneUpdate::Missing) => return None,
        Err(e) => {
            return Some(Outcome::Failed(UserError::new(
                format!("failed to update the exit nodes of SDN zone `{zone_id}`: {e}"),
                Some("check Proxmox connectivity and the zone".to_owned()),
            )));
        }
    }
    info!(zone = %zone_id, exit_nodes = ?spec.exit_nodes, primary = ?spec.exit_node_primary,
          "staged new exit nodes for the zone");
    match nephos_store::sdn_apply::request(pool).await {
        Ok(ticket) => r.status.apply_ticket = Some(ticket),
        // The edit is staged; the next run sees the zone up to date and the
        // drift detector reports a running zone that still differs.
        Err(e) => warn!("failed to request an SDN apply ticket for the exit nodes: {e}"),
    }
    wait("sdn apply: exit nodes updated")
}
