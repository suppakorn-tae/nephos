//! Full clones of guarded Nephos guests, including stopped image sources.

use reqwest::Method;

use crate::client::{CloneRequest, GuestKind, PveClient, upid_from};
use crate::error::{Error, GuardViolation, Result};
use crate::guard::valid_name;
use crate::task::Upid;
use crate::types::{PowerState, Vm};

impl PveClient {
    /// Full-clone a Nephos VM or template into `new_vmid`, in the Nephos pool.
    /// The clone inherits the source's tags. Returns the task to wait on, or
    /// `None` when `new_vmid` already exists as a Nephos VM (retry-safe).
    pub async fn clone_vm(&self, req: &CloneRequest) -> Result<Option<Upid>> {
        self.config.guard.check_vmid(req.new_vmid)?;
        let source = self.require_vm(req.source_vmid).await?;
        if self.find_vm(req.new_vmid).await?.is_some() {
            return Ok(None);
        }
        self.submit_full_clone(req, &source, None).await
    }

    async fn submit_full_clone(
        &self,
        req: &CloneRequest,
        source: &Vm,
        description: Option<&str>,
    ) -> Result<Option<Upid>> {
        let mut form = vec![
            ("newid", req.new_vmid.to_string()),
            ("full", "1".into()),
            ("pool", self.config.guard.pool().to_owned()),
        ];
        if let Some(name) = &req.name {
            form.push(("name", name.clone()));
        }
        if let Some(description) = description {
            form.push(("description", description.to_owned()));
        }
        for (key, value) in [("target", &req.target_node), ("storage", &req.storage)] {
            if let Some(v) = value {
                if !valid_name(v) {
                    return Err(Error::Config(format!("invalid {key} `{v}`")));
                }
                form.push((key, v.clone()));
            }
        }
        let request = self
            .request(
                Method::POST,
                &[
                    "nodes",
                    &source.node,
                    "qemu",
                    &source.vmid.to_string(),
                    "clone",
                ],
            )?
            .form(&form);
        self.verify_write_quorum().await?;
        if description.is_some() {
            // Make the live power check the last request before submitting the clone.
            self.check_image_source_power(source).await?;
        }
        let upid = Self::response(request).await?;
        Ok(Some(upid_from(&upid)?))
    }

    /// Verify the source's resource identity and live stopped state.
    pub async fn stopped_image_source(&self, vmid: u32, identity: &str) -> Result<Vm> {
        let source = self.identified_image_source(vmid, identity).await?;
        self.check_image_source_power(&source).await?;
        Ok(source)
    }

    async fn identified_image_source(&self, vmid: u32, identity: &str) -> Result<Vm> {
        let source = self.require_vm(vmid).await?;
        if source.config_str("description").as_deref() != Some(identity) {
            return Err(GuardViolation::NotOwned {
                kind: "image source",
                id: vmid.to_string(),
                why: "VM identity differs from the recorded resource".into(),
            }
            .into());
        }
        Ok(source)
    }

    async fn check_image_source_power(&self, source: &Vm) -> Result<()> {
        let vmid = source.vmid;
        let status = self.guest_status(GuestKind::Vm, &source.node, vmid).await?;
        if let Some(lock) = status.lock.clone().or_else(|| source.config_str("lock")) {
            return Err(Error::Locked { vmid, lock });
        }
        if status.power() != PowerState::Stopped
            || status
                .qmpstatus
                .as_deref()
                .is_some_and(|qmp| qmp != "stopped")
        {
            return Err(Error::ImageSourceNotStopped { vmid });
        }
        Ok(())
    }

    /// Full-clone an identified, stopped VM on its current node. The clone
    /// has a build-specific description so a retry can prove its identity.
    pub async fn clone_stopped_image_source(
        &self,
        req: &CloneRequest,
        identity: &str,
        node: &str,
        description: &str,
    ) -> Result<Option<Upid>> {
        if req.source_vmid == req.new_vmid || req.target_node.is_some() || description.is_empty() {
            return Err(Error::Config("invalid image clone target".into()));
        }
        self.guard().check_vmid(req.new_vmid)?;
        if let Some(target) = self.find_vm(req.new_vmid).await? {
            if target.config_str("description").as_deref() == Some(description) {
                return Ok(None);
            }
            return Err(GuardViolation::NotOwned {
                kind: "image clone",
                id: req.new_vmid.to_string(),
                why: "VM identity differs from the build".into(),
            }
            .into());
        }
        let source = self
            .identified_image_source(req.source_vmid, identity)
            .await?;
        if source.node != node {
            return Err(Error::WrongNode {
                vmid: source.vmid,
                found: source.node,
                expected: node.to_owned(),
            });
        }
        self.submit_full_clone(req, &source, Some(description))
            .await
    }
}
