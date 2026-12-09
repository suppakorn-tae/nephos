//! The Proxmox SDN operations the VPC provider needs, behind a trait so the
//! provider can be unit-tested with a fake instead of a real cluster.

use std::result::Result as StdResult;
use std::time::Duration;

use async_trait::async_trait;
use nephos_core::provider::{Outcome, UserError, WaitReason};
use pve_client::{Zone, ZoneSpec};
use tracing::warn;

use crate::VpcCtx;

/// Abstraction over Proxmox SDN operations so the provider can be unit-tested
/// with a fake instead of a real cluster.
#[async_trait]
pub trait SdnClient: Send + Sync {
    /// List Nephos-owned EVPN zones.
    async fn list_zones(&self) -> StdResult<Vec<Zone>, pve_client::Error>;
    /// Stage (or adopt) an EVPN zone. `false` when it already exists.
    async fn ensure_zone(&self, spec: &ZoneSpec) -> StdResult<bool, pve_client::Error>;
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
