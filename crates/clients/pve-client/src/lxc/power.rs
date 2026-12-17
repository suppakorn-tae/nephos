//! Guarded LXC power actions pinned to the caller's expected node.

use crate::client::{GuestKind, PveClient, upid_from};
use crate::error::{Error, Result};
use crate::task::Upid;
use crate::types::PowerState;

use super::PreparedLxcTask;

impl PveClient {
    /// Like [`Self::start_lxc`], but only on `expected_node`. Returns
    /// [`Error::WrongNode`] without a power request if the container is on
    /// another node, or `None` if it is already running on the expected node.
    pub async fn start_lxc_on(&self, vmid: u32, expected_node: &str) -> Result<Option<Upid>> {
        self.power_lxc_on(vmid, expected_node, "start", PowerState::Running)
            .await
    }

    /// Like [`Self::stop_lxc`], but only on `expected_node`. Returns
    /// [`Error::WrongNode`] without a power request if the container is on
    /// another node, or `None` if it is already stopped on the expected node.
    pub async fn stop_lxc_on(&self, vmid: u32, expected_node: &str) -> Result<Option<Upid>> {
        self.power_lxc_on(vmid, expected_node, "stop", PowerState::Stopped)
            .await
    }

    /// Like [`Self::shutdown_lxc`], but only on `expected_node`. Returns
    /// [`Error::WrongNode`] without a power request if the container is on
    /// another node, or `None` if it is already stopped on the expected node.
    pub async fn shutdown_lxc_on(&self, vmid: u32, expected_node: &str) -> Result<Option<Upid>> {
        self.power_lxc_on(vmid, expected_node, "shutdown", PowerState::Stopped)
            .await
    }

    /// Guard the target and check its node before preparing a start on
    /// `expected_node`. The lookup refuses with [`Error::WrongNode`] (no
    /// request is built) when the container is elsewhere, and the prepared
    /// POST goes to `expected_node`, never to a node found by a later lookup.
    /// `None` when it is already running there.
    pub async fn prepare_lxc_start_on(
        &self,
        vmid: u32,
        expected_node: &str,
    ) -> Result<Option<PreparedLxcTask<'_>>> {
        self.prepare_lxc_power_on(vmid, expected_node, "start", PowerState::Running)
            .await
    }

    /// Like [`Self::prepare_lxc_start_on`] for a stop; `None` when it is
    /// already stopped on `expected_node`.
    pub async fn prepare_lxc_stop_on(
        &self,
        vmid: u32,
        expected_node: &str,
    ) -> Result<Option<PreparedLxcTask<'_>>> {
        self.prepare_lxc_power_on(vmid, expected_node, "stop", PowerState::Stopped)
            .await
    }

    async fn power_lxc_on(
        &self,
        vmid: u32,
        expected_node: &str,
        action: &'static str,
        done_when: PowerState,
    ) -> Result<Option<Upid>> {
        match self
            .prepare_lxc_power_on(vmid, expected_node, action, done_when)
            .await?
        {
            Some(send) => send.await.map(Some),
            None => Ok(None),
        }
    }

    async fn prepare_lxc_power_on(
        &self,
        vmid: u32,
        expected_node: &str,
        action: &'static str,
        done_when: PowerState,
    ) -> Result<Option<PreparedLxcTask<'_>>> {
        let lxc = self.require_lxc(vmid).await?;
        if lxc.node != expected_node {
            return Err(Error::WrongNode {
                vmid,
                expected: expected_node.to_owned(),
                found: lxc.node,
            });
        }
        if self
            .guest_status(GuestKind::Lxc, expected_node, vmid)
            .await?
            .power()
            == done_when
        {
            return Ok(None);
        }
        let node = expected_node.to_owned();
        Ok(Some(Box::pin(async move {
            let upid = self
                .send(
                    reqwest::Method::POST,
                    &["nodes", &node, "lxc", &vmid.to_string(), "status", action],
                    &[],
                    &[],
                )
                .await?;
            upid_from(&upid)
        })))
    }
}
