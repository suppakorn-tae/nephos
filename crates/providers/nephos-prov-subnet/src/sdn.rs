//! The SDN abstraction behind the subnet provider.
//!
//! The real world is touched exclusively through [`PveClient`](pve_client::PveClient)
//! (ARC-01). [`Sdn`] is a trait so the provider can be unit-tested with
//! [`FakeSdn`] instead of a Proxmox cluster. Every method is idempotent
//! (ARC-03): `ensure_*` creates only when the object is absent and
//! `delete_*` deletes only when it is present.

use std::net::Ipv4Addr;

use pve_client::{PveClient, SubnetSpec, VnetSpec};

/// An error from staging or applying SDN objects in Proxmox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SdnError(pub String);

impl std::fmt::Display for SdnError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SdnError {}

impl From<pve_client::Error> for SdnError {
    fn from(e: pve_client::Error) -> Self {
        SdnError(e.to_string())
    }
}

/// Stages VNets and subnets in Proxmox SDN (ARC-01).
#[async_trait::async_trait]
pub trait Sdn: Send + Sync {
    /// Stage a VNet in the given zone. `true` when it was created, `false`
    /// when it already existed with the same VNI.
    async fn ensure_vnet(
        &self,
        zone: &str,
        vnet_id: &str,
        vni: u32,
        alias: &str,
    ) -> Result<bool, SdnError>;

    /// Stage an SDN subnet in a VNet with its gateway and SNAT flag.
    /// `true` when created, `false` when it already exists.
    async fn ensure_subnet(
        &self,
        vnet_id: &str,
        cidr: &str,
        gateway: Ipv4Addr,
        snat: bool,
    ) -> Result<bool, SdnError>;

    /// Stage removal of an SDN subnet. `true` when removed, `false` when
    /// already gone.
    async fn delete_subnet(&self, vnet_id: &str, cidr: &str) -> Result<bool, SdnError>;

    /// Stage removal of a VNet. `true` when removed, `false` when already
    /// gone.
    async fn delete_vnet(&self, vnet_id: &str) -> Result<bool, SdnError>;

    /// `PUT /cluster/sdn`: make every staged change live. Harmless when
    /// nothing is staged.
    async fn apply(&self) -> Result<(), SdnError>;
}

/// Backed by the real Proxmox client.
pub struct PveSdn {
    pub(crate) pve: PveClient,
}

#[async_trait::async_trait]
impl Sdn for PveSdn {
    async fn ensure_vnet(
        &self,
        zone: &str,
        vnet_id: &str,
        vni: u32,
        alias: &str,
    ) -> Result<bool, SdnError> {
        self.pve
            .ensure_vnet(&VnetSpec {
                id: vnet_id.to_owned(),
                zone: zone.to_owned(),
                vni,
                alias: Some(alias.to_owned()),
            })
            .await
            .map_err(SdnError::from)
    }

    async fn ensure_subnet(
        &self,
        vnet_id: &str,
        cidr: &str,
        gateway: Ipv4Addr,
        snat: bool,
    ) -> Result<bool, SdnError> {
        self.pve
            .ensure_subnet(&SubnetSpec {
                vnet: vnet_id.to_owned(),
                cidr: cidr.to_owned(),
                gateway,
                snat,
            })
            .await
            .map_err(SdnError::from)
    }

    async fn delete_subnet(&self, vnet_id: &str, cidr: &str) -> Result<bool, SdnError> {
        self.pve
            .delete_subnet(vnet_id, cidr)
            .await
            .map_err(SdnError::from)
    }

    async fn delete_vnet(&self, vnet_id: &str) -> Result<bool, SdnError> {
        self.pve.delete_vnet(vnet_id).await.map_err(SdnError::from)
    }

    async fn apply(&self) -> Result<(), SdnError> {
        self.pve
            .apply_sdn()
            .await
            .map(|_| ())
            .map_err(SdnError::from)
    }
}

/// An in-memory fake SDN for unit tests (feature `test-util`).
#[cfg(any(test, feature = "test-util"))]
#[derive(Debug, Default, Clone)]
pub struct FakeSdn {
    vnets: VnetStore,
    subnets: SubnetStore,
    applied: AppliedStore,
}

#[cfg(any(test, feature = "test-util"))]
type VnetStore = std::sync::Arc<std::sync::Mutex<Vec<(String, String, u32, String)>>>;
#[cfg(any(test, feature = "test-util"))]
type SubnetStore = std::sync::Arc<std::sync::Mutex<Vec<(String, String, bool)>>>;
#[cfg(any(test, feature = "test-util"))]
type AppliedStore = std::sync::Arc<std::sync::Mutex<u32>>;

#[cfg(any(test, feature = "test-util"))]
impl FakeSdn {
    pub fn new() -> Self {
        Self {
            vnets: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            subnets: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            applied: std::sync::Arc::new(std::sync::Mutex::new(0)),
        }
    }

    pub fn applied(&self) -> bool {
        self.applied_count() > 0
    }

    /// How many times `apply` ran.
    pub fn applied_count(&self) -> u32 {
        *self.applied.lock().expect("fake sdn lock")
    }

    pub fn vnets(&self) -> Vec<(String, String, u32, String)> {
        self.vnets.lock().expect("fake sdn lock").clone()
    }

    /// `(vnet, cidr, snat)` of every staged subnet.
    pub fn subnets(&self) -> Vec<(String, String, bool)> {
        self.subnets.lock().expect("fake sdn lock").clone()
    }
}

#[cfg(any(test, feature = "test-util"))]
#[async_trait::async_trait]
impl Sdn for FakeSdn {
    async fn ensure_vnet(
        &self,
        zone: &str,
        vnet_id: &str,
        vni: u32,
        alias: &str,
    ) -> Result<bool, SdnError> {
        let mut vnets = self.vnets.lock().expect("fake sdn lock");
        if let Some((_, _, existing_vni, _)) = vnets.iter().find(|(id, _, _, _)| id == vnet_id) {
            if *existing_vni == vni {
                return Ok(false);
            }
            return Err(SdnError(format!(
                "vnet `{vnet_id}` already exists with VNI {existing_vni}"
            )));
        }
        vnets.push((zone.to_owned(), vnet_id.to_owned(), vni, alias.to_owned()));
        Ok(true)
    }

    async fn ensure_subnet(
        &self,
        vnet_id: &str,
        cidr: &str,
        _gateway: Ipv4Addr,
        snat: bool,
    ) -> Result<bool, SdnError> {
        let mut subnets = self.subnets.lock().expect("fake sdn lock");
        if subnets.iter().any(|(v, c, _)| v == vnet_id && c == cidr) {
            return Ok(false);
        }
        subnets.push((vnet_id.to_owned(), cidr.to_owned(), snat));
        Ok(true)
    }

    async fn delete_subnet(&self, vnet_id: &str, cidr: &str) -> Result<bool, SdnError> {
        let mut subnets = self.subnets.lock().expect("fake sdn lock");
        let before = subnets.len();
        subnets.retain(|(v, c, _)| !(v == vnet_id && c == cidr));
        Ok(subnets.len() < before)
    }

    async fn delete_vnet(&self, vnet_id: &str) -> Result<bool, SdnError> {
        let mut vnets = self.vnets.lock().expect("fake sdn lock");
        let before = vnets.len();
        vnets.retain(|(_, id, _, _)| id != vnet_id);
        Ok(vnets.len() < before)
    }

    async fn apply(&self) -> Result<(), SdnError> {
        *self.applied.lock().expect("fake sdn lock") += 1;
        Ok(())
    }
}
