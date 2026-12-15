//! Task recovery and guarded disk cleanup for a submitted full snapshot clone.

use std::collections::BTreeMap;
use std::time::Duration;

use reqwest::Method;
use serde::Deserialize;
use serde_json::Value;

use crate::client::upid_from;
use crate::guard::valid_name;
use crate::types::ResourceEntry;
use crate::volume_storage::{VolumeOwner, disk_source, is_disk_key};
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

    /// Reap the destination of a settled saved-image clone, identified by its
    /// build-specific description and name. The caller must retain the
    /// reservation, stop the guest, and wait for the returned task.
    pub async fn reclaim_image_clone(
        &self,
        node: &str,
        source: u32,
        vmid: u32,
        build: uuid::Uuid,
    ) -> Result<Option<Upid>> {
        self.guard().check_vmid(vmid)?;
        let source = self.require_vm(source).await?;
        let recovery = self.require_recovery(node, vmid)?;
        let description = format!("nephos-create-token={build}");
        let name = format!("nephos-saved-{build}");
        self.reap_clone(&recovery, node, &source, vmid, &description, Some(&name))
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
        // The inventory omits a guest's pool when the token lacks Pool.Audit on it,
        // so a missing pool reads as "unpooled" only with complete visibility.
        let permissions: Value = recovery
            .get(&["access", "permissions"], &[("path", "/pool".into())])
            .await?;
        if !matches!(permissions["/pool"]["Pool.Audit"], Value::Bool(true))
            && permissions["/pool"]["Pool.Audit"].as_u64() != Some(1)
        {
            return Err(refuse_clone(
                vmid,
                "pool visibility is incomplete: grant propagated Pool.Audit on /pool",
            ));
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
        if let Some(lock) = config.get("lock") {
            // Only root@pam may clear it (`skiplock`); the scoped token cannot.
            return Err(Error::OperatorLockRequired {
                node: node.to_owned(),
                vmid,
                lock: lock.as_str().unwrap_or("unknown").to_owned(),
            });
        }
        // PVE deletes the clone's owned, attached disks. Orphan disks must
        // pass the separate storage and guest-reference checks below.
        let task = recovery
            .send(Method::DELETE, &["nodes", node, "qemu", &id], &[], &[])
            .await?;
        Ok(Some(upid_from(&task)?))
    }

    pub(super) fn require_recovery(&self, node: &str, vmid: u32) -> Result<Self> {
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

    /// Destroy the exact destination of a settled catalog clone or conversion.
    /// The caller must hold that build's checkpointed VMID reservation, ensure
    /// its submitted tasks are settled, and retain the reservation through cleanup.
    /// Proxmox still enforces guest permissions: a guest left outside the pool
    /// with a clone lock is an operator condition, never a retried destroy.
    pub async fn delete_reserved_catalog_clone(
        &self,
        node: &str,
        storage: &str,
        source: u32,
        vmid: u32,
        name: &str,
    ) -> Result<Option<Upid>> {
        let owner = self.snapshot_clone_owner(node, storage, vmid)?;
        self.guard().check_vmid(source)?;
        if source == vmid || !name.starts_with("nephos-catalog-") {
            return Err(owner.refuse("invalid catalog clone identity"));
        }
        if self.vmid_occupancy(vmid).await? == VmidOccupancy::Free {
            return Ok(None);
        }
        let mut guests = self.volume_guests().await?;
        self.catalog_clone_member(&owner, &guests)?;
        guests.retain(|guest| guest.vm.vmid != Some(vmid));
        let disks = self.snapshot_clone_disks(&owner).await?;
        let volids: Vec<_> = disks.iter().map(String::as_str).collect();
        self.check_disk_references(&owner, &volids, guests, None)
            .await?;

        // Refresh the cluster's ownership and the guest's config after scanning
        // references. A failed clone can leave a nameless config locked for clone.
        for id in [source, vmid] {
            if self.node_has_active_vm_mutations(node, id).await? {
                return Err(Error::Locked {
                    vmid: id,
                    lock: "catalog cleanup is waiting for an active task".into(),
                });
            }
        }
        let guests = self.volume_guests().await?;
        let member = self.catalog_clone_member(&owner, &guests)?;
        let vmid = vmid.to_string();
        let path = ["nodes", node, "qemu", &vmid];
        for current in ["0", "1"] {
            let config: BTreeMap<String, Value> = self
                .get(
                    &["nodes", node, "qemu", &vmid, "config"],
                    &[("current", current.into())],
                )
                .await?;
            // Proxmox applies a clone's `pool` only as the clone finishes, so a
            // crash before that leaves a nameless guest outside the pool with
            // `lock: clone` on it. Only root@pam may pass `skiplock`, and a
            // scoped token has no permission on a guest outside its pool, so
            // this credential can neither destroy nor unlock it.
            let clone_lock = config.get("lock").and_then(Value::as_str) == Some("clone");
            match config.get("name") {
                Some(value) if value.as_str() == Some(name) => {}
                None if clone_lock => {}
                _ => return Err(owner.refuse("the guest name does not match the catalog build")),
            }
            if member.vm.pool.is_some() {
                let tags = config.get("tags").and_then(Value::as_str).unwrap_or("");
                self.guard().check_tag(owner.vmid, tags)?;
            }
            for (_, value) in config.iter().filter(|(key, _)| is_disk_key(key)) {
                let disk = value.as_str().and_then(disk_source);
                if !disk
                    .is_some_and(|disk| matches!(disk, "none" | "cdrom") || volids.contains(&disk))
                {
                    return Err(owner.refuse("the catalog clone has an unverified disk"));
                }
            }
            if let Some(lock) = config.get("lock").and_then(Value::as_str) {
                if clone_lock {
                    return Err(Error::OperatorLockRequired {
                        node: node.to_owned(),
                        vmid: owner.vmid,
                        lock: lock.to_owned(),
                    });
                }
                return Err(owner.refuse("the catalog clone has an unexpected lock"));
            }
        }
        // Proxmox can remove attached disks during destroy. Leave additional
        // disks for the individually guarded storage cleanup.
        let task = self.send(Method::DELETE, &path, &[], &[]).await?;
        Ok(Some(upid_from(&task)?))
    }

    fn catalog_clone_member<'a>(
        &self,
        owner: &VolumeOwner,
        guests: &'a [ResourceEntry],
    ) -> Result<&'a ResourceEntry> {
        let mut matched = guests
            .iter()
            .filter(|guest| guest.vm.vmid == Some(owner.vmid));
        let member = matched
            .next()
            .ok_or_else(|| owner.refuse("the occupied clone VMID is missing from inventory"))?;
        if matched.next().is_some()
            || member.kind != "qemu"
            || member.vm.node.as_deref() != Some(owner.node.as_str())
            || member
                .vm
                .pool
                .as_deref()
                .is_some_and(|pool| pool != self.guard().pool())
        {
            return Err(owner.refuse("the catalog clone conflicts with another guest"));
        }
        Ok(member)
    }
}

pub(super) fn valid_location(name: &str) -> bool {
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
