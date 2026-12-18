//! The Proxmox SDN operations the VPC provider needs, behind a trait so the
//! provider can be unit-tested with a fake instead of a real cluster.

use std::result::Result as StdResult;
use std::time::Duration;

use async_trait::async_trait;
use nephos_core::provider::{Outcome, UserError, WaitReason};
use pve_client::{Zone, ZoneSpec, ZoneUpdate};
use tracing::warn;

use crate::VpcCtx;
use crate::exit_nodes::{self, ExitNodes};

/// How long to wait before looking for an exit node again.
const EXIT_NODE_RETRY: Duration = Duration::from_secs(10);

/// The desired Proxmox zone for a VPC's allocated zone ID and VRF VNI, with
/// the exit nodes chosen from the host inventory. The controller is the
/// cluster-wide, pre-created one (`NEPHOS_EVPN_CONTROLLER`); Nephos never
/// creates or changes it.
pub(crate) fn zone_spec(controller: &str, id: String, vrf_vxlan: u32, exit: ExitNodes) -> ZoneSpec {
    ZoneSpec {
        id,
        controller: controller.to_owned(),
        vrf_vxlan,
        exit_nodes: exit.nodes,
        exit_node_primary: exit.primary,
        nodes: vec![],
    }
}

/// The zone as the drift detector expects it: the controller and the VRF
/// are known from Nephos's records, the exit nodes are left empty because
/// they come from the host inventory (the detector checks them against it).
pub fn drift_zone_spec(controller: String) -> impl Fn(String, u32) -> ZoneSpec + Send + Sync {
    move |id, vrf_vxlan| ZoneSpec {
        id,
        controller: controller.clone(),
        vrf_vxlan,
        exit_nodes: vec![],
        exit_node_primary: None,
        nodes: vec![],
    }
}

/// The zone to stage for a VPC. A zone that already exists is adopted with
/// the exit nodes it has, so a resume never needs the hosts to be healthy
/// again. A new zone gets its exit nodes from the host inventory; with none
/// to choose, the step waits (never fails, never creates a zone without
/// egress) until a healthy exit host appears. `Err` is the outcome to return.
pub(crate) async fn desired_zone(
    ctx: &VpcCtx,
    id: &str,
    vrf_vxlan: u32,
) -> StdResult<ZoneSpec, Outcome> {
    let zones = ctx.sdn.list_zones().await.map_err(|e| {
        Outcome::Failed(UserError::new(
            format!("failed to list SDN zones: {e}"),
            Some("check Proxmox connectivity".to_owned()),
        ))
    })?;
    let exit = if let Some(zone) = zones.iter().find(|z| z.id == id) {
        ExitNodes::observed(zone)
    } else {
        let Some(pool) = &ctx.pool else {
            return Err(Outcome::Failed(UserError::new(
                "no database to choose the exit nodes from",
                None,
            )));
        };
        match exit_nodes::load(pool).await {
            Ok(Some(exit)) => exit,
            Ok(None) => {
                return Err(Outcome::Wait(
                    WaitReason::new(
                        "no healthy exit node: enroll a host whose agent is running \
                         (or mark one with exit_priority)",
                    ),
                    EXIT_NODE_RETRY,
                ));
            }
            Err(e) => {
                warn!("failed to read the host inventory for the exit nodes: {e}");
                return Err(Outcome::Wait(
                    WaitReason::new("reading the exit nodes, retrying"),
                    EXIT_NODE_RETRY,
                ));
            }
        }
    };
    Ok(zone_spec(
        &ctx.evpn_controller,
        id.to_owned(),
        vrf_vxlan,
        exit,
    ))
}

/// Abstraction over Proxmox SDN operations so the provider can be unit-tested
/// with a fake instead of a real cluster.
#[async_trait]
pub trait SdnClient: Send + Sync {
    /// List Nephos-owned EVPN zones.
    async fn list_zones(&self) -> StdResult<Vec<Zone>, pve_client::Error>;
    /// Stage (or adopt) an EVPN zone. `false` when it already exists.
    async fn ensure_zone(&self, spec: &ZoneSpec) -> StdResult<bool, pve_client::Error>;
    /// Stage new exit nodes (and primary) on an existing zone, nothing else.
    async fn update_zone(&self, spec: &ZoneSpec) -> StdResult<ZoneUpdate, pve_client::Error>;
    /// Stage removal of an EVPN zone. `false` when it is already gone.
    async fn delete_zone(&self, id: &str) -> StdResult<bool, pve_client::Error>;
}

#[async_trait]
impl SdnClient for pve_client::PveClient {
    async fn list_zones(&self) -> StdResult<Vec<Zone>, pve_client::Error> {
        self.list_zones().await
    }

    async fn ensure_zone(&self, spec: &ZoneSpec) -> StdResult<bool, pve_client::Error> {
        self.ensure_zone(spec).await
    }

    async fn update_zone(&self, spec: &ZoneSpec) -> StdResult<ZoneUpdate, pve_client::Error> {
        self.update_zone(spec).await
    }

    async fn delete_zone(&self, id: &str) -> StdResult<bool, pve_client::Error> {
        self.delete_zone(id).await
    }
}

/// Take an SDN apply ticket, store it in `ticket_field`, and wait for the
/// batched applier to apply it. A store error waits too (with a `warn!`)
/// instead of failing: the applier will catch up.
pub(crate) async fn take_sdn_ticket(
    ctx: &VpcCtx,
    ticket_field: &mut Option<i64>,
    reason: &str,
) -> Outcome {
    let Some(pool) = &ctx.pool else {
        return Outcome::Failed(UserError::new("no database for the SDN apply", None));
    };
    match nephos_store::sdn_apply::request(pool).await {
        Ok(t) => {
            *ticket_field = Some(t);
            Outcome::Wait(WaitReason::new(reason), Duration::from_secs(3))
        }
        Err(e) => {
            warn!("failed to request an SDN apply ticket: {e}");
            Outcome::Wait(WaitReason::new(reason), Duration::from_secs(3))
        }
    }
}
