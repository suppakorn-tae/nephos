//! Full clones of guarded Nephos guests, including stopped image sources.

use std::future::Future;
use std::time::Duration;

use reqwest::Method;
use serde_json::Value;
use uuid::Uuid;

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

    /// Run guarded reads and validate a full clone before preparing its POST.
    /// Returns `None` for an existing destination. Poll the returned future
    /// only after persisting the submission intent when recovery depends on it.
    pub async fn prepare_vm_clone<'a>(
        &'a self,
        req: &CloneRequest,
    ) -> Result<Option<impl Future<Output = Result<Upid>> + Send + use<'a>>> {
        self.config.guard.check_vmid(req.new_vmid)?;
        let source = self.require_vm(req.source_vmid).await?;
        if self.find_vm(req.new_vmid).await?.is_some() {
            return Ok(None);
        }
        let mut form = vec![
            ("newid", req.new_vmid.to_string()),
            ("full", "1".into()),
            ("pool", self.config.guard.pool().to_owned()),
        ];
        if let Some(name) = &req.name {
            form.push(("name", name.clone()));
        }
        for (key, value) in [("target", &req.target_node), ("storage", &req.storage)] {
            if let Some(v) = value {
                if !valid_name(v) {
                    return Err(Error::Config(format!("invalid {key} `{v}`")));
                }
                form.push((key, v.clone()));
            }
        }
        Ok(Some(async move {
            let upid = self
                .send(
                    Method::POST,
                    &[
                        "nodes",
                        &source.node,
                        "qemu",
                        &source.vmid.to_string(),
                        "clone",
                    ],
                    &[],
                    &form,
                )
                .await?;
            upid_from(&upid)
        }))
    }

    async fn submit_full_clone(
        &self,
        req: &CloneRequest,
        source: &Vm,
        image: Option<(&str, &str)>,
    ) -> Result<Option<Upid>> {
        let mut form = vec![
            ("newid", req.new_vmid.to_string()),
            ("full", "1".into()),
            ("pool", self.config.guard.pool().to_owned()),
        ];
        if let Some(name) = &req.name {
            form.push(("name", name.clone()));
        }
        if let Some((description, snapshot)) = image {
            form.push(("description", description.to_owned()));
            form.push(("snapname", snapshot.to_owned()));
        }
        for (key, value) in [("target", &req.target_node), ("storage", &req.storage)] {
            if let Some(v) = value {
                if !valid_name(v) {
                    return Err(Error::Config(format!("invalid {key} `{v}`")));
                }
                form.push((key, v.clone()));
            }
        }
        let upid = self
            .send(
                Method::POST,
                &[
                    "nodes",
                    &source.node,
                    "qemu",
                    &source.vmid.to_string(),
                    "clone",
                ],
                &[],
                &form,
            )
            .await?;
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
        check_source_identity(&source, identity)?;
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

    /// Take a build-specific snapshot for a later stopped-source clone.
    pub async fn capture_image_source(
        &self,
        vmid: u32,
        identity: &str,
        node: &str,
        build: Uuid,
        timeout: Duration,
    ) -> Result<()> {
        let source = self.image_source_on(vmid, identity, node).await?;
        ImageSnapshot::new(identity, build)
            .capture(self, &source, timeout)
            .await
    }

    async fn image_source_on(&self, vmid: u32, identity: &str, node: &str) -> Result<Vm> {
        let source = self.identified_image_source(vmid, identity).await?;
        if source.node != node {
            return Err(Error::WrongNode {
                vmid,
                found: source.node,
                expected: node.to_owned(),
            });
        }
        Ok(source)
    }

    /// Full-clone a snapshot taken while the identified source was stopped.
    /// The snapshot and clone have build-specific markers for retry recovery.
    pub async fn clone_stopped_image_source(
        &self,
        req: &CloneRequest,
        identity: &str,
        node: &str,
        build: Uuid,
    ) -> Result<Option<Upid>> {
        if req.source_vmid == req.new_vmid || req.target_node.is_some() {
            return Err(Error::Config("invalid image clone target".into()));
        }
        let description = format!("nephos-create-token={build}");
        self.guard().check_vmid(req.new_vmid)?;
        if let Some(target) = self.find_vm(req.new_vmid).await? {
            if target.config_str("description").as_deref() == Some(&description) {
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
            .image_source_on(req.source_vmid, identity, node)
            .await?;
        let snapshot = ImageSnapshot::new(identity, build);
        snapshot.verify_stopped(self, &source).await?;
        self.submit_full_clone(req, &source, Some((&description, &snapshot.name)))
            .await
    }

    /// Remove the build's temporary source snapshot after its clone settles.
    pub async fn delete_image_source_snapshot(
        &self,
        vmid: u32,
        identity: &str,
        build: Uuid,
    ) -> Result<Option<Upid>> {
        let Some(source) = self.find_vm(vmid).await? else {
            return Ok(None);
        };
        check_source_identity(&source, identity)?;
        if self
            .node_has_active_vm_mutations(&source.node, vmid)
            .await?
        {
            return Err(Error::Locked {
                vmid,
                lock: "active task".into(),
            });
        }
        let snapshot = ImageSnapshot::new(identity, build);
        if snapshot.find(self, &source).await?.is_none() {
            return Ok(None);
        }
        if let Some(lock) = source.config_str("lock") {
            // A deletion that failed in storage leaves `snapshot-delete` behind
            // and Proxmox rejects every further delete at that lock. Only
            // root@pam can clear it, so the scoped credential cannot retry past it.
            if lock == "snapshot-delete" {
                return Err(Error::OperatorLockRequired {
                    node: source.node,
                    vmid,
                    lock,
                });
            }
            return Err(Error::Locked { vmid, lock });
        }
        let upid = self
            .send(
                Method::DELETE,
                &[
                    "nodes",
                    &source.node,
                    "qemu",
                    &vmid.to_string(),
                    "snapshot",
                    &snapshot.name,
                ],
                &[],
                &[],
            )
            .await?;
        Ok(Some(upid_from(&upid)?))
    }
}

fn check_source_identity(source: &Vm, identity: &str) -> Result<()> {
    if source.config_str("description").as_deref() != Some(identity) {
        return Err(GuardViolation::NotOwned {
            kind: "image source",
            id: source.vmid.to_string(),
            why: "VM identity differs from the recorded resource".into(),
        }
        .into());
    }
    Ok(())
}

struct ImageSnapshot {
    name: String,
    description: String,
}

impl ImageSnapshot {
    fn new(identity: &str, build: Uuid) -> Self {
        Self {
            name: format!("ns{}", build.simple()),
            description: format!("nephos-save-{build} {identity}"),
        }
    }

    async fn find(&self, pve: &PveClient, source: &Vm) -> Result<Option<Value>> {
        let snapshots: Vec<Value> = pve
            .get(
                &[
                    "nodes",
                    &source.node,
                    "qemu",
                    &source.vmid.to_string(),
                    "snapshot",
                ],
                &[],
            )
            .await?;
        let snapshot = snapshots
            .into_iter()
            .find(|entry| entry["name"] == self.name);
        if let Some(entry) = &snapshot
            && entry["description"] != self.description
        {
            return Err(GuardViolation::NotOwned {
                kind: "image source snapshot",
                id: self.name.clone(),
                why: "snapshot marker differs from the build".into(),
            }
            .into());
        }
        Ok(snapshot)
    }

    async fn capture(&self, pve: &PveClient, source: &Vm, timeout: Duration) -> Result<()> {
        if self.find(pve, source).await?.is_some() {
            return Ok(());
        }
        let vmid = source.vmid;
        pve.verify_write_quorum().await?;
        pve.check_image_source_power(source).await?;
        // PVE samples power with the config mutex used by start and holds its
        // snapshot lock through capture. A running VM gets RAM state with vmstate=1.
        let upid = PveClient::response(
            pve.request(
                Method::POST,
                &["nodes", &source.node, "qemu", &vmid.to_string(), "snapshot"],
            )?
            .form(&[
                ("snapname", self.name.as_str()),
                ("description", self.description.as_str()),
                ("vmstate", "1"),
            ]),
        )
        .await?;
        pve.wait_task(&upid_from(&upid)?, timeout).await
    }

    async fn verify_stopped(&self, pve: &PveClient, source: &Vm) -> Result<()> {
        let vmid = source.vmid;
        let snapshot = self.find(pve, source).await?.ok_or_else(|| {
            Error::Decode(format!("image source snapshot {} is missing", self.name))
        })?;
        if let Some(state) = snapshot.get("snapstate") {
            return Err(Error::Locked {
                vmid,
                lock: format!("snapshot {}: {state}", self.name),
            });
        }
        match &snapshot["vmstate"] {
            Value::Bool(false) => Ok(()),
            Value::Number(n) if n.as_i64() == Some(0) => Ok(()),
            Value::Bool(true) => Err(Error::ImageSourceNotStopped { vmid }),
            Value::Number(n) if n.as_i64() == Some(1) => Err(Error::ImageSourceNotStopped { vmid }),
            _ => Err(Error::Decode(format!(
                "invalid VM state for snapshot {}",
                self.name
            ))),
        }
    }
}
