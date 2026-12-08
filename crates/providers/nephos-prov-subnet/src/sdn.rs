//! The SDN abstraction behind the subnet provider.
//!
//! The real world is touched exclusively through [`PveClient`](pve_client::PveClient)
//! (ARC-01). [`Sdn`] is a trait so the provider can be unit-tested with
//! [`FakeSdn`] instead of a Proxmox cluster. Every method is idempotent
//! (ARC-03): `ensure_*` creates only when the object is absent and
//! `delete_*` deletes only when it is present.

use std::net::Ipv4Addr;

use pve_client::{PveClient, SubnetSpec, SubnetUpdate, Upid, VnetSpec};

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

/// Where an SDN apply task stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApplyState {
    /// Still running on the cluster.
    Running,
    /// Finished: every staged change is live.
    Done,
    /// Finished with an error (the task's exit status).
    Failed(String),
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

    /// Change the SNAT flag of an existing subnet in place (no delete and
    /// recreate, so running guests keep their gateway). Repeating it is a
    /// no-op; a subnet that is gone is [`SubnetUpdate::Missing`].
    async fn update_subnet(
        &self,
        vnet_id: &str,
        cidr: &str,
        snat: bool,
    ) -> Result<SubnetUpdate, SdnError>;

    /// Stage removal of an SDN subnet. `true` when removed, `false` when
    /// already gone.
    async fn delete_subnet(&self, vnet_id: &str, cidr: &str) -> Result<bool, SdnError>;

    /// Stage removal of a VNet. `true` when removed, `false` when already
    /// gone.
    async fn delete_vnet(&self, vnet_id: &str) -> Result<bool, SdnError>;

    /// `PUT /cluster/sdn`: make every staged change live. Harmless when
    /// nothing is staged. Returns the task ID (UPID) to follow with
    /// [`Sdn::apply_state`].
    async fn apply(&self) -> Result<String, SdnError>;

    /// How the apply task `upid` stands. An `Err` is a failure to ask (the
    /// task may still be running); a failed task is [`ApplyState::Failed`].
    async fn apply_state(&self, upid: &str) -> Result<ApplyState, SdnError>;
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

    async fn update_subnet(
        &self,
        vnet_id: &str,
        cidr: &str,
        snat: bool,
    ) -> Result<SubnetUpdate, SdnError> {
        self.pve
            .update_subnet(vnet_id, cidr, snat)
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

    async fn apply(&self) -> Result<String, SdnError> {
        self.pve
            .apply_sdn()
            .await
            .map(|upid| upid.to_string())
            .map_err(SdnError::from)
    }

    async fn apply_state(&self, upid: &str) -> Result<ApplyState, SdnError> {
        let upid = Upid::parse(upid)?;
        let st = self.pve.task_status(&upid).await?;
        if st.status != "stopped" {
            return Ok(ApplyState::Running);
        }
        let exit = st.exitstatus.unwrap_or_default();
        Ok(if exit == "OK" || exit.starts_with("WARNINGS") {
            ApplyState::Done
        } else {
            ApplyState::Failed(exit)
        })
    }
}

/// An in-memory fake SDN for unit tests (feature `test-util`).
#[cfg(any(test, feature = "test-util"))]
#[derive(Debug, Default, Clone)]
pub struct FakeSdn {
    vnets: VnetStore,
    subnets: SubnetStore,
    applied: AppliedStore,
    knobs: std::sync::Arc<std::sync::Mutex<Knobs>>,
}

/// Failure injection for tests.
#[cfg(any(test, feature = "test-util"))]
#[derive(Debug, Default)]
struct Knobs {
    /// `ensure_subnet` fails while set.
    fail_ensure_subnet: bool,
    /// `apply_state` answers `Running` this many more times.
    running_polls: u32,
    /// The apply task ends in failure.
    task_fails: bool,
    /// How many subnets were deleted.
    subnet_deletes: u32,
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
            knobs: std::sync::Arc::default(),
        }
    }

    /// Make `ensure_subnet` fail (or work again).
    pub fn fail_ensure_subnet(&self, on: bool) {
        self.knobs.lock().expect("fake sdn lock").fail_ensure_subnet = on;
    }

    /// The apply task stays `Running` for the next `n` polls.
    pub fn apply_runs_for(&self, n: u32) {
        self.knobs.lock().expect("fake sdn lock").running_polls = n;
    }

    /// The apply task ends in failure.
    pub fn apply_task_fails(&self, on: bool) {
        self.knobs.lock().expect("fake sdn lock").task_fails = on;
    }

    /// How many times `delete_subnet` removed something.
    pub fn subnet_deletes(&self) -> u32 {
        self.knobs.lock().expect("fake sdn lock").subnet_deletes
    }

    /// Remove a subnet behind the provider's back.
    pub fn remove_subnet(&self, vnet_id: &str, cidr: &str) {
        self.subnets
            .lock()
            .expect("fake sdn lock")
            .retain(|(v, c, _)| !(v == vnet_id && c == cidr));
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
        if self.knobs.lock().expect("fake sdn lock").fail_ensure_subnet {
            return Err(SdnError("injected ensure_subnet failure".into()));
        }
        let mut subnets = self.subnets.lock().expect("fake sdn lock");
        if subnets.iter().any(|(v, c, _)| v == vnet_id && c == cidr) {
            return Ok(false);
        }
        subnets.push((vnet_id.to_owned(), cidr.to_owned(), snat));
        Ok(true)
    }

    async fn update_subnet(
        &self,
        vnet_id: &str,
        cidr: &str,
        snat: bool,
    ) -> Result<SubnetUpdate, SdnError> {
        let mut subnets = self.subnets.lock().expect("fake sdn lock");
        let Some(found) = subnets
            .iter_mut()
            .find(|(v, c, _)| v == vnet_id && c == cidr)
        else {
            return Ok(SubnetUpdate::Missing);
        };
        if found.2 == snat {
            return Ok(SubnetUpdate::Unchanged);
        }
        found.2 = snat;
        Ok(SubnetUpdate::Changed)
    }

    async fn delete_subnet(&self, vnet_id: &str, cidr: &str) -> Result<bool, SdnError> {
        let mut subnets = self.subnets.lock().expect("fake sdn lock");
        let before = subnets.len();
        subnets.retain(|(v, c, _)| !(v == vnet_id && c == cidr));
        let removed = subnets.len() < before;
        if removed {
            self.knobs.lock().expect("fake sdn lock").subnet_deletes += 1;
        }
        Ok(removed)
    }

    async fn delete_vnet(&self, vnet_id: &str) -> Result<bool, SdnError> {
        let mut vnets = self.vnets.lock().expect("fake sdn lock");
        let before = vnets.len();
        vnets.retain(|(_, id, _, _)| id != vnet_id);
        Ok(vnets.len() < before)
    }

    async fn apply(&self) -> Result<String, SdnError> {
        let mut n = self.applied.lock().expect("fake sdn lock");
        *n += 1;
        Ok(format!(
            "UPID:node-1:0000{:04X}:00000000:00000000:reloadnetwork::root@pam:",
            *n
        ))
    }

    async fn apply_state(&self, _upid: &str) -> Result<ApplyState, SdnError> {
        let mut k = self.knobs.lock().expect("fake sdn lock");
        if k.running_polls > 0 {
            k.running_polls -= 1;
            return Ok(ApplyState::Running);
        }
        Ok(if k.task_fails {
            ApplyState::Failed("ERROR: reload failed".into())
        } else {
            ApplyState::Done
        })
    }
}
