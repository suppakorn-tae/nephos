//! Guarded cleanup of the disks a stranded snapshot clone left on its target storage.

use reqwest::Method;
use serde::Deserialize;

use super::recovery::valid_location;
use crate::client::upid_from;
use crate::guard::Guard;
use crate::storage::valid_volume_id;
use crate::types::ResourceEntry;
use crate::volume_storage::VolumeOwner;
use crate::{Error, PveClient, Result, Upid, VmidOccupancy};

#[derive(Deserialize)]
struct DiskTask {
    upid: String,
}

impl PveClient {
    /// Refuse a clone if its reserved VMID already holds a guest or disk on its target storage.
    pub async fn check_snapshot_clone_target(
        &self,
        node: &str,
        storage: &str,
        vmid: u32,
    ) -> Result<()> {
        let owner = self.snapshot_clone_owner(node, storage, vmid)?;
        if self.vmid_occupancy(vmid).await? != VmidOccupancy::Free
            || !self.snapshot_clone_disks(&owner).await?.is_empty()
        {
            return Err(owner.refuse("the clone target already holds a guest or disk"));
        }
        Ok(())
    }

    /// Free one disk left by a failed clone or template conversion. The caller must
    /// retain the VMID and storage reservation, establish inactivity, and wait for the task.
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
        let Some(volid) = self.snapshot_clone_disks(&owner).await?.into_iter().next() else {
            return Ok(None);
        };
        let recovery = self.require_recovery(node, vmid)?;
        // A lost DELETE reply leaves its task running; wait for it, never submit twice.
        if let Some(task) = recovery.active_disk_delete(node, storage, vmid).await? {
            return Ok(Some(task));
        }
        if recovery.node_has_active_vm_mutations(node, vmid).await? {
            return Err(Error::Locked {
                vmid,
                lock: "active task".into(),
            });
        }
        let guests = recovery.check_volume_owner(&owner).await?;
        // Snapshot destinations can use shared storage. Check guests on every node.
        recovery
            .check_disk_references(&owner, &[&volid], guests, None)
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

    /// PVE indexes `imgdel` as `<vmid>@<storage>`, so the `vmid` task filter never sees it.
    async fn active_disk_delete(
        &self,
        node: &str,
        storage: &str,
        vmid: u32,
    ) -> Result<Option<Upid>> {
        let tasks: Vec<DiskTask> = self
            .get(
                &["nodes", node, "tasks"],
                &[
                    ("source", "active".into()),
                    ("typefilter", "imgdel".into()),
                    ("limit", "100".into()),
                ],
            )
            .await?;
        let id = format!("{vmid}@{storage}");
        let mut found = None;
        for task in tasks {
            let upid = Upid::parse(&task.upid)?;
            let mut parts = task.upid.split(':').skip(5);
            if upid.node() != node
                || parts.next() != Some("imgdel")
                || parts.next() != Some(id.as_str())
            {
                continue;
            }
            // Only adopt a task this credential submitted.
            if parts.next() != Some(self.config.token_id.as_str()) || found.is_some() {
                return Err(Error::Locked {
                    vmid,
                    lock: "active task".into(),
                });
            }
            found = Some(upid);
        }
        Ok(found)
    }

    pub(crate) fn snapshot_clone_owner(
        &self,
        node: &str,
        storage: &str,
        vmid: u32,
    ) -> Result<VolumeOwner> {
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

    pub(crate) async fn snapshot_clone_disks(&self, owner: &VolumeOwner) -> Result<Vec<String>> {
        let owner_dir = format!("{}/", owner.vmid);
        let stem = format!("vm-{}-", owner.vmid);
        let base_stem = format!("base-{}-", owner.vmid);
        let disk_prefixes = [format!("{stem}disk-"), format!("{base_stem}disk-")];
        let mut disks = Vec::new();
        for volume in self
            .storage_content(&owner.node, &owner.storage, None)
            .await?
        {
            let path = volume.volid.split_once(':').map_or("", |(_, path)| path);
            let file = path.rsplit('/').next().unwrap_or_default();
            if volume.vmid != Some(owner.vmid)
                && !file.starts_with(&stem)
                && !file.starts_with(&base_stem)
            {
                continue;
            }
            let basename = file.split_once('.').map_or(file, |(name, _)| name);
            let indexed_disk = disk_prefixes
                .iter()
                .find_map(|prefix| basename.strip_prefix(prefix.as_str()))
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
            disks.push(volume.volid);
        }
        Ok(disks)
    }
}

/// True when `vmid`'s guest is a member of the Nephos pool.
pub(super) fn destination_in_pool(guests: &[ResourceEntry], vmid: u32, guard: &Guard) -> bool {
    guests
        .iter()
        .any(|g| g.vm.vmid == Some(vmid) && guard.is_our_pool(g.vm.pool.as_deref()))
}
