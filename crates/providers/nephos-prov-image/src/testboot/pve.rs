//! Implements guarded Proxmox operations for image test boots.

use pve_client::{AgentExec, GuardViolation, PowerState, PveClient, VmidOccupancy};

use super::*;

/// The real [`VmOps`]: every call goes through the guarded `pve-client`
/// (ARC-01), which enforces the VMID range, the Nephos pool and the Nephos
/// tag before Proxmox is ever asked (ISO-01/02).
#[derive(Debug, Clone)]
pub struct PveOps {
    client: PveClient,
}

impl PveOps {
    /// Wrap a client. Nothing is sent yet.
    pub fn new(client: PveClient) -> Self {
        Self { client }
    }
}

#[async_trait::async_trait]
impl VmOps for PveOps {
    async fn clone_vm(&self, req: &CloneRequest) -> OpsResult<Option<Upid>> {
        self.client.clone_vm(req).await
    }

    async fn recover_clone(&self, template: u32, vmid: u32, name: &str) -> OpsResult<bool> {
        let source =
            self.client.find_vm(template).await?.ok_or_else(|| {
                PveError::Config("cannot locate the test clone's template".into())
            })?;
        // qmclone is indexed by the source VMID while start, stop and
        // destroy are indexed by the target. Check before looking for the
        // guest, which can be absent while those tasks are still active.
        for id in [template, vmid] {
            if self
                .client
                .node_has_active_vm_mutations(&source.node, id)
                .await?
            {
                return Err(PveError::Locked {
                    vmid: id,
                    lock: "active task".into(),
                });
            }
        }
        let source_token = create_token(source.config_str("description").as_deref());
        match self.client.find_vm(vmid).await? {
            Some(vm)
                if let Some(clone_name) = vm.config_str("name")
                    && source_token.is_none_or(|token| {
                        create_token(vm.config_str("description").as_deref()) == Some(token)
                    })
                    // Older reservations used the VMID-only name. The
                    // inherited template token identifies their build.
                    && (clone_name == name
                        || source_token.is_some() && clone_name == format!("nephos-test-boot-{vmid}")) =>
            {
                if vm.node != source.node
                    && self
                        .client
                        .node_has_active_vm_mutations(&vm.node, vmid)
                        .await?
                {
                    return Err(PveError::Locked {
                        vmid,
                        lock: "active task".into(),
                    });
                }
                if let Some(lock) = vm.config_str("lock") {
                    return Err(PveError::Locked { vmid, lock });
                }
                Ok(true)
            }
            None if self.client.vmid_occupancy(vmid).await? == VmidOccupancy::Free => Ok(false),
            _ => Err(GuardViolation::NotOwned {
                kind: "image test clone",
                id: vmid.to_string(),
                why: "VMID is occupied by another guest".into(),
            }
            .into()),
        }
    }

    async fn reclaim_stranded_clone(
        &self,
        req: &TestBootRequest,
        timeout: Duration,
    ) -> OpsResult<bool> {
        let source = self
            .client
            .find_vm(req.template_vmid)
            .await?
            .ok_or_else(|| PveError::Config("cannot locate the test clone's template".into()))?;
        self.client
            .reclaim_clone(
                &source.node,
                req.template_vmid,
                req.vmid,
                &req.name,
                timeout,
            )
            .await
            .map_err(|error| match error {
                PveError::Guard(_) => PveError::RecoveryBlocked {
                    node: source.node,
                    vmid: req.vmid,
                    reason: "the stranded guest does not match the build's reservation",
                },
                error => error,
            })?;
        Ok(true)
    }

    async fn free_clone_disk(
        &self,
        node: &str,
        storage: &str,
        vmid: u32,
    ) -> OpsResult<Option<Upid>> {
        let freed = self
            .client
            .free_snapshot_clone_disk(node, storage, vmid)
            .await;
        freed.map_err(|error| match error {
            PveError::Guard(_) => PveError::RecoveryBlocked {
                node: node.to_owned(),
                vmid,
                reason: "a disk at the reserved VMID is not verifiably this build's",
            },
            error => error,
        })
    }

    async fn wait_task(&self, upid: &Upid, timeout: Duration) -> OpsResult<()> {
        self.client.wait_task(upid, timeout).await
    }

    async fn set_vm_config(&self, vmid: u32, update: &VmConfigUpdate) -> OpsResult<()> {
        self.client.set_vm_config(vmid, update).await
    }

    async fn start_vm(&self, vmid: u32) -> OpsResult<Option<Upid>> {
        self.client.start_vm(vmid).await
    }

    async fn stop_vm(&self, vmid: u32) -> OpsResult<Option<Upid>> {
        self.client.stop_vm(vmid).await
    }

    async fn delete_vm(&self, vmid: u32) -> OpsResult<Option<Upid>> {
        self.client.delete_vm(vmid).await
    }

    async fn is_running(&self, vmid: u32) -> OpsResult<bool> {
        Ok(self.client.vm_status(vmid).await?.power() == PowerState::Running)
    }

    async fn agent_ping(&self, vmid: u32) -> OpsResult<()> {
        self.client.agent_ping(vmid).await
    }

    async fn agent_exec(&self, vmid: u32, command: &[String]) -> OpsResult<u64> {
        self.client
            .agent_exec(vmid, &AgentExec::new(command.to_vec()))
            .await
    }

    async fn agent_exec_status(&self, vmid: u32, pid: u64) -> OpsResult<AgentExecStatus> {
        self.client.agent_exec_status(vmid, pid).await
    }

    async fn console_booted(&self, vmid: u32, deadline: Duration) -> OpsResult<bool> {
        console::observe(&self.client, vmid, deadline).await
    }

    async fn console_ok(&self, vmid: u32) -> OpsResult<bool> {
        match self.client.term_ticket(vmid, Some(0)).await {
            Ok(_ticket) => Ok(true),
            // A refused read is never a missing console: say so.
            Err(e @ PveError::Guard(_)) => Err(e),
            Err(_serial_error) => match self.client.vnc_ticket(vmid).await {
                Ok(_ticket) => Ok(true),
                Err(e @ PveError::Guard(_)) => Err(e),
                Err(_) => Ok(false),
            },
        }
    }
}

pub(crate) fn create_token(description: Option<&str>) -> Option<Uuid> {
    let description = description?.trim();
    // A few older templates used a bare UUID as the description.
    Uuid::parse_str(
        description
            .strip_prefix("nephos-create-token=")
            .unwrap_or(description),
    )
    .ok()
}

#[cfg(test)]
mod tests {
    use axum::{Json, Router, routing::get};
    use serde_json::json;

    use super::*;
    use crate::testutil::mock_pve;

    #[tokio::test]
    async fn clone_recovery_checks_project_token_for_current_and_legacy_names() {
        let token = "nephos-create-token=0190e0a0-0000-7000-8000-000000000001";
        let other = "nephos-create-token=0190e0a0-0000-7000-8000-000000000002";
        for (name, description, owned) in [
            ("nephos-test-current", other, false),
            ("nephos-test-current", token, true),
            ("nephos-test-boot-10002", token, true),
            ("nephos-test-boot-10002", other, false),
        ] {
            let pve = mock_pve(
                Router::new()
                    .route(
                        "/api2/json/pools/nephos",
                        get(async || {
                            Json(json!({"data": {"members": [
                                {"type": "qemu", "vmid": 10001, "node": "node-1"},
                                {"type": "qemu", "vmid": 10002, "node": "node-1"}
                            ]}}))
                        }),
                    )
                    .route(
                        "/api2/json/nodes/node-1/tasks",
                        get(async || Json(json!({"data": []}))),
                    )
                    .route(
                        "/api2/json/nodes/node-1/qemu/10001/config",
                        get(async move || {
                            Json(json!({"data": {
                                "tags": pve_client::DEFAULT_TAG, "description": token
                            }}))
                        }),
                    )
                    .route(
                        "/api2/json/nodes/node-1/qemu/10002/config",
                        get(async move || {
                            Json(json!({"data": {
                                "tags": pve_client::DEFAULT_TAG, "name": name, "description": description
                            }}))
                        }),
                    ),
            )
            .await;
            let result = PveOps::new(pve)
                .recover_clone(10001, 10002, "nephos-test-current")
                .await;
            if owned {
                assert!(result.unwrap());
            } else {
                assert!(
                    matches!(
                        result,
                        Err(PveError::Guard(GuardViolation::NotOwned { .. }))
                    ),
                    "{result:?}"
                );
            }
        }
    }
}
