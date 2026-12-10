//! Proxmox operations used by the gateway provider, with a seam for tests.

use std::time::Duration;

use async_trait::async_trait;
use pve_client::{
    Lxc, LxcCreate, LxcNet, PreparedLxcCreate, PveClient, Result, TaskStatus, Upid, VmStatus,
    VmidOccupancy,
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
    ) -> Result<Option<PreparedLxcCreate<'a>>>;

    async fn start_lxc(&self, vmid: u32) -> Result<Option<Upid>>;

    async fn stop_lxc(&self, vmid: u32) -> Result<Option<Upid>>;

    async fn delete_lxc(&self, vmid: u32) -> Result<Option<Upid>>;

    /// Sets the container's legs; `true` when Proxmox was asked to change them.
    async fn set_lxc_nets(&self, vmid: u32, nets: &[LxcNet]) -> Result<bool>;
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
    ) -> Result<Option<PreparedLxcCreate<'a>>> {
        PveClient::prepare_lxc_create(self, req).await
    }

    async fn start_lxc(&self, vmid: u32) -> Result<Option<Upid>> {
        PveClient::start_lxc(self, vmid).await
    }

    async fn stop_lxc(&self, vmid: u32) -> Result<Option<Upid>> {
        PveClient::stop_lxc(self, vmid).await
    }

    async fn delete_lxc(&self, vmid: u32) -> Result<Option<Upid>> {
        PveClient::delete_lxc(self, vmid).await
    }

    async fn set_lxc_nets(&self, vmid: u32, nets: &[LxcNet]) -> Result<bool> {
        PveClient::set_lxc_nets(self, vmid, nets).await
    }
}
