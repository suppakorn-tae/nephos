//! Guarded LXC power actions pinned to the caller's expected node.

use crate::client::{GuestKind, PveClient, upid_from};
use crate::error::{Error, Result};
use crate::task::Upid;
use crate::types::PowerState;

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

    async fn power_lxc_on(
        &self,
        vmid: u32,
        expected_node: &str,
        action: &str,
        done_when: PowerState,
    ) -> Result<Option<Upid>> {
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
        let upid = self
            .send(
                reqwest::Method::POST,
                &[
                    "nodes",
                    expected_node,
                    "lxc",
                    &vmid.to_string(),
                    "status",
                    action,
                ],
                &[],
                &[],
            )
            .await?;
        Ok(Some(upid_from(&upid)?))
    }
}
