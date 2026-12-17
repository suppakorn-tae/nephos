//! Proxmox operations used by the gateway provider, with a seam for tests.

use std::time::Duration;

use async_trait::async_trait;
use pve_client::{
    Error, GuardViolation, Lxc, LxcCreate, LxcNet, PreparedLxcNets, PreparedLxcTask, PveClient,
    Result, TaskStatus, Upid, VmStatus, VmidOccupancy,
};

#[async_trait]
pub trait GatewayPve: Send + Sync {
    async fn ensure_appliance(
        &self,
        node: &str,
        storage: &str,
        prefix: &str,
    ) -> Result<(String, Option<Upid>)>;

    /// Polls a task until it stops or `timeout` passes (at least one poll).
    async fn wait_task(&self, upid: &Upid, timeout: Duration) -> Result<()>;

    async fn task_status(&self, upid: &Upid) -> Result<TaskStatus>;

    async fn vmid_occupancy(&self, vmid: u32) -> Result<VmidOccupancy>;

    async fn find_lxc(&self, vmid: u32) -> Result<Option<Lxc>>;

    async fn lxc_status(&self, vmid: u32) -> Result<VmStatus>;

    async fn prepare_lxc_create<'a>(
        &'a self,
        req: &'a LxcCreate,
        fresh: bool,
    ) -> Result<Option<PreparedLxcTask<'a>>>;

    /// Prepares a start pinned to `node`: refuses with `WrongNode` (no POST)
    /// when the container is elsewhere, and posts to `node` only.
    async fn prepare_lxc_start_on(
        &self,
        vmid: u32,
        node: &str,
    ) -> Result<Option<PreparedLxcTask<'_>>>;

    /// Like [`Self::prepare_lxc_start_on`], for a stop.
    async fn prepare_lxc_stop_on(
        &self,
        vmid: u32,
        node: &str,
    ) -> Result<Option<PreparedLxcTask<'_>>>;

    async fn prepare_lxc_delete(&self, vmid: u32) -> Result<Option<PreparedLxcTask<'_>>>;

    async fn prepare_lxc_nets(
        &self,
        vmid: u32,
        nets: &[LxcNet],
    ) -> Result<Option<PreparedLxcNets<'_>>>;
}

#[async_trait]
impl GatewayPve for PveClient {
    async fn ensure_appliance(
        &self,
        node: &str,
        storage: &str,
        prefix: &str,
    ) -> Result<(String, Option<Upid>)> {
        PveClient::ensure_appliance(self, node, storage, prefix).await
    }

    async fn wait_task(&self, upid: &Upid, timeout: Duration) -> Result<()> {
        PveClient::wait_task(self, upid, timeout).await
    }

    async fn task_status(&self, upid: &Upid) -> Result<TaskStatus> {
        PveClient::task_status(self, upid).await
    }

    async fn vmid_occupancy(&self, vmid: u32) -> Result<VmidOccupancy> {
        PveClient::vmid_occupancy(self, vmid).await
    }

    async fn find_lxc(&self, vmid: u32) -> Result<Option<Lxc>> {
        PveClient::find_lxc(self, vmid).await
    }

    async fn lxc_status(&self, vmid: u32) -> Result<VmStatus> {
        PveClient::lxc_status(self, vmid).await
    }

    async fn prepare_lxc_create<'a>(
        &'a self,
        req: &'a LxcCreate,
        fresh: bool,
    ) -> Result<Option<PreparedLxcTask<'a>>> {
        let prepared = PveClient::prepare_lxc_create(self, req).await;
        if !fresh {
            return prepared;
        }
        match prepared {
            Err(Error::Guard(GuardViolation::MissingTag { .. })) => Ok(None),
            Ok(Some(_)) if self.vmid_occupancy(req.vmid).await? == VmidOccupancy::Occupied => {
                Ok(None)
            }
            prepared => prepared,
        }
    }

    async fn prepare_lxc_start_on(
        &self,
        vmid: u32,
        node: &str,
    ) -> Result<Option<PreparedLxcTask<'_>>> {
        PveClient::prepare_lxc_start_on(self, vmid, node).await
    }

    async fn prepare_lxc_stop_on(
        &self,
        vmid: u32,
        node: &str,
    ) -> Result<Option<PreparedLxcTask<'_>>> {
        PveClient::prepare_lxc_stop_on(self, vmid, node).await
    }

    async fn prepare_lxc_delete(&self, vmid: u32) -> Result<Option<PreparedLxcTask<'_>>> {
        PveClient::prepare_lxc_delete(self, vmid).await
    }

    async fn prepare_lxc_nets(
        &self,
        vmid: u32,
        nets: &[LxcNet],
    ) -> Result<Option<PreparedLxcNets<'_>>> {
        PveClient::prepare_lxc_nets(self, vmid, nets).await
    }
}
