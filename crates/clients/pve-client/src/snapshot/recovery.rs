//! Task recovery and guarded disk cleanup for a submitted full snapshot clone.

use std::collections::BTreeMap;
use std::time::Duration;

use reqwest::Method;
use serde::Deserialize;
use serde_json::Value;

use crate::client::upid_from;
use crate::guard::valid_name;
use crate::storage::valid_volume_id;
use crate::types::ResourceEntry;
use crate::volume_storage::VolumeOwner;
use crate::{Error, GuardViolation, PveClient, Result, Upid, Vm, VmidOccupancy};

#[derive(Deserialize)]
struct CloneTask {
    upid: String,
}

#[derive(Deserialize)]
struct LogLine {
    t: String,
}

impl PveClient {
    /// Destroy a stranded full clone. The caller must hold the build's target
    /// reservation and establish that the original submission has settled.
    /// The source must pass the usual guard. The destination must be on the
    /// reserved node and have the exact clone name, inherited description,
    /// and management tag. A clone that never acquired a pool may qualify;
    /// a guest in another pool never does.
    pub async fn reclaim_clone(
        &self,
        node: &str,
        source: u32,
        vmid: u32,
        name: &str,
        timeout: Duration,
    ) -> Result<()> {
        self.guard().check_vmid(vmid)?;
        if !valid_location(name) {
            return Err(Error::Config("invalid clone recovery identity".into()));
        }
        let source_vm = self.require_vm(source).await?;
        let description = source_vm
            .config
            .get("description")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| refuse_clone(vmid, "the source has no ownership marker"))?;
        let recovery = self.require_recovery(node, vmid)?;
        if let Some(task) = self
            .reap_clone(&recovery, node, &source_vm, vmid, description, Some(name))
            .await?
        {
            recovery.wait_task(&task, timeout).await?;
        }
        Ok(())
    }

    /// Reap the destination of a settled snapshot clone. The caller must
    /// retain the original reservation and wait for the returned task.
    pub async fn reclaim_snapshot_clone(
        &self,
        node: &str,
        source: u32,
        vmid: u32,
        destination: uuid::Uuid,
    ) -> Result<Option<Upid>> {
        self.guard().check_vmid(vmid)?;
        let source = self.require_vm(source).await?;
        let recovery = self.require_recovery(node, vmid)?;
        let description = format!("nephos-uid-{destination}");
        self.reap_clone(&recovery, node, &source, vmid, &description, None)
            .await
    }

    async fn reap_clone(
        &self,
        recovery: &Self,
        node: &str,
        source: &Vm,
        vmid: u32,
        description: &str,
        name: Option<&str>,
    ) -> Result<Option<Upid>> {
        if source.vmid == vmid || !valid_location(node) {
            return Err(Error::Config("invalid clone recovery placement".into()));
        }
        // The recovery token must see tasks from both identities.
        for (task_node, id) in [(source.node.as_str(), source.vmid), (node, vmid)] {
            if recovery.node_has_active_vm_mutations(task_node, id).await? {
                return Err(Error::Locked {
                    vmid: id,
                    lock: "active task".into(),
                });
            }
        }
        if self.vmid_occupancy(vmid).await? == VmidOccupancy::Free {
            return Ok(None);
        }
        let inventory: Vec<ResourceEntry> = recovery
            .get(&["cluster", "resources"], &[("type", "vm".into())])
            .await?;
        let mut matches = inventory.iter().filter(|entry| entry.vm.vmid == Some(vmid));
        let Some(entry) = matches.next() else {
            return Err(refuse_clone(
                vmid,
                "the occupied VMID is absent from recovery inventory",
            ));
        };
        if matches.next().is_some()
            || entry.kind != "qemu"
            || entry.vm.node.as_deref() != Some(node)
            || entry
                .vm
                .pool
                .as_deref()
                .is_some_and(|pool| pool != self.guard().pool())
        {
            return Err(refuse_clone(
                vmid,
                "the target's type, placement or pool does not match",
            ));
        }
        let id = vmid.to_string();
        let config: BTreeMap<String, Value> = recovery
            .get(&["nodes", node, "qemu", &id, "config"], &[])
            .await?;
        self.guard().check_tag(
            vmid,
            config
                .get("tags")
                .and_then(Value::as_str)
                .unwrap_or_default(),
        )?;
        if name.is_some_and(|name| config.get("name").and_then(Value::as_str) != Some(name))
            || config.get("description").and_then(Value::as_str) != Some(description)
        {
            return Err(refuse_clone(
                vmid,
                "the target ownership marker or name does not match",
            ));
        }
        if config.contains_key("lock") {
            return Err(Error::RecoveryBlocked {
                node: node.to_owned(),
                vmid,
                reason: "verify the task is stopped and clear the stale lock in Proxmox as root@pam",
            });
        }
        // PVE deletes the clone's owned, attached disks. Orphan disks must
        // pass the separate storage and guest-reference checks below.
        let task = recovery
            .send(Method::DELETE, &["nodes", node, "qemu", &id], &[], &[])
            .await?;
        Ok(Some(upid_from(&task)?))
    }

    fn require_recovery(&self, node: &str, vmid: u32) -> Result<Self> {
        self.recovery_transport()
            .ok_or_else(|| Error::RecoveryUnavailable {
                node: node.to_owned(),
                vmid,
            })
    }

    /// Find a recent clone submitted by this token for the exact source and target.
    /// PVE indexes qmclone by source VMID. The log identifies the target.
    pub async fn recover_snapshot_clone_task(
        &self,
        node: &str,
        source: u32,
        target: u32,
        since: i64,
        until: i64,
    ) -> Result<Option<Upid>> {
        self.guard().check_vmid(source)?;
        self.guard().check_vmid(target)?;
        if source == target || !valid_location(node) {
            return Err(Error::Config("invalid snapshot clone task identity".into()));
        }
        let tasks: Vec<CloneTask> = self
            .get(
                &["nodes", node, "tasks"],
                &[
                    ("source", "all".into()),
                    ("typefilter", "qmclone".into()),
                    ("vmid", source.to_string()),
                    ("since", since.to_string()),
                    ("until", until.to_string()),
                    ("limit", "100".into()),
                ],
            )
            .await?;
        let target_line = format!("creating a clone of VM {source} with ID {target}");
        let source_id = source.to_string();
        let mut matched = None;
        for task in tasks {
            let upid = Upid::parse(&task.upid)?;
            let mut parts = task.upid.split(':').skip(4);
            let start = parts
                .next()
                .and_then(|value| i64::from_str_radix(value, 16).ok());
            if upid.node() != node
                || start.is_none_or(|start| !(since..=until).contains(&start))
                || parts.next() != Some("qmclone")
                || parts.next() != Some(source_id.as_str())
                || parts.next() != Some(self.config.token_id.as_str())
            {
                continue;
            }
            let log: Vec<LogLine> = match self
                .get(
                    &["nodes", node, "tasks", upid.as_str(), "log"],
                    &[("limit", "50".into())],
                )
                .await
            {
                Ok(log) => log,
                Err(error) if error.is_not_found() => continue,
                Err(error) => return Err(error),
            };
            if log.iter().any(|line| line.t.trim_end() == target_line) {
                if matched.as_ref().is_some_and(|seen| seen != &upid) {
                    return Err(crate::GuardViolation::NotOwned {
                        kind: "snapshot clone task",
                        id: target.to_string(),
                        why: "multiple tasks match the reserved VMID".into(),
                    }
                    .into());
                }
                matched = Some(upid);
            }
        }
        Ok(matched)
    }

    /// Refuse a clone if its reserved VMID already holds a guest or disk on its target storage.
    pub async fn check_snapshot_clone_target(
        &self,
        node: &str,
        storage: &str,
        vmid: u32,
    ) -> Result<()> {
        let owner = self.snapshot_clone_owner(node, storage, vmid)?;
        if self.vmid_occupancy(vmid).await? != VmidOccupancy::Free
            || self.snapshot_clone_disk(&owner).await?.is_some()
        {
            return Err(owner.refuse("the clone target already holds a guest or disk"));
        }
        Ok(())
    }

    /// Free one disk left by a failed snapshot clone. The caller must retain the original
    /// VMID and storage reservation, establish that cloning stopped, and wait for the task.
    pub async fn free_snapshot_clone_disk(
        &self,
        node: &str,
        storage: &str,
        vmid: u32,
    ) -> Result<Option<Upid>> {
        let owner = self.snapshot_clone_owner(node, storage, vmid)?;
        if self.vmid_occupancy(vmid).await? != VmidOccupancy::Free {
            return Err(owner.refuse("the clone VMID is occupied"));
        }
        let Some(volid) = self.snapshot_clone_disk(&owner).await? else {
            return Ok(None);
        };
        let recovery = self.require_recovery(node, vmid)?;
        if recovery.node_has_active_vm_mutations(node, vmid).await? {
            return Err(Error::Locked {
                vmid,
                lock: "active task".into(),
            });
        }
        let guests = recovery.check_volume_owner(&owner).await?;
        // Snapshot destinations can use shared storage. Check guests on every node.
        recovery
            .check_disk_references(&owner, &volid, guests, None)
            .await?;
        let task = recovery
            .send(
                Method::DELETE,
                &["nodes", node, "storage", storage, "content", &volid],
                &[],
                &[],
            )
            .await?;
        Ok(Some(upid_from(&task)?))
    }

    fn snapshot_clone_owner(&self, node: &str, storage: &str, vmid: u32) -> Result<VolumeOwner> {
        self.guard().check_vmid(vmid)?;
        if !valid_location(node) || !valid_location(storage) {
            return Err(Error::Config("invalid snapshot clone placement".into()));
        }
        Ok(VolumeOwner {
            node: node.to_owned(),
            storage: storage.to_owned(),
            vmid,
        })
    }

    async fn snapshot_clone_disk(&self, owner: &VolumeOwner) -> Result<Option<String>> {
        let owner_dir = format!("{}/", owner.vmid);
        let stem = format!("vm-{}-", owner.vmid);
        let mut disk = None;
        for volume in self
            .storage_content(&owner.node, &owner.storage, None)
            .await?
        {
            let path = volume.volid.split_once(':').map_or("", |(_, path)| path);
            let file = path.rsplit('/').next().unwrap_or_default();
            if volume.vmid != Some(owner.vmid) && !file.starts_with(&stem) {
                continue;
            }
            let basename = file.split_once('.').map_or(file, |(name, _)| name);
            let indexed_disk = basename
                .strip_prefix(&format!("{stem}disk-"))
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
            if volume.vmid != Some(owner.vmid)
                || volume
                    .content
                    .as_deref()
                    .is_some_and(|kind| kind != "images")
                || !valid_volume_id(&volume.volid)
                || !volume.volid.starts_with(&format!("{}:", owner.storage))
                || (path != file && path.strip_prefix(&owner_dir) != Some(file))
                || (!indexed_disk && basename != format!("{stem}cloudinit"))
                || file
                    .split_once('.')
                    .is_some_and(|(_, ext)| !matches!(ext, "raw" | "qcow2" | "vmdk"))
            {
                return Err(owner.refuse("a disk at the reserved VMID has ambiguous ownership"));
            }
            if disk.is_none() {
                disk = Some(volume.volid);
            }
        }
        Ok(disk)
    }
}

fn valid_location(name: &str) -> bool {
    valid_name(name) && !matches!(name, "." | "..")
}

fn refuse_clone(vmid: u32, why: &str) -> Error {
    GuardViolation::NotOwned {
        kind: "stranded clone",
        id: vmid.to_string(),
        why: why.into(),
    }
    .into()
}
