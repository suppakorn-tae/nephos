//! Proxmox operations used by the gateway provider, with a seam for tests.

use async_trait::async_trait;
use pve_client::{PveClient, Result, TaskStatus, Upid};

#[async_trait]
pub trait GatewayPve: Send + Sync {
    async fn ensure_appliance(
        &self,
        node: &str,
        storage: &str,
        prefix: &str,
    ) -> Result<(String, Option<Upid>)>;

    async fn task_state(&self, upid: &Upid) -> Result<TaskStatus>;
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

    async fn task_state(&self, upid: &Upid) -> Result<TaskStatus> {
        self.task_status(upid).await
    }
}
