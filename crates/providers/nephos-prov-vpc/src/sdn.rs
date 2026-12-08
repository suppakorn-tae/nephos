//! The Proxmox SDN operations the VPC provider needs, behind a trait so the
//! provider can be unit-tested with a fake instead of a real cluster.

use std::result::Result as StdResult;

use async_trait::async_trait;
use pve_client::{Upid, Zone, ZoneSpec};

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
    /// Apply staged SDN changes cluster-wide.
    async fn apply_sdn(&self) -> StdResult<Upid, pve_client::Error>;
    /// How many times `apply_sdn` has been called (test observability only).
    async fn apply_count(&self) -> u32 {
        let _ = self;
        0
    }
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

    async fn apply_sdn(&self) -> StdResult<Upid, pve_client::Error> {
        self.apply_sdn().await
    }
}
