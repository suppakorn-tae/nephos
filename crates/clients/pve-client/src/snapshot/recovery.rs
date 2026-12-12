//! Task recovery and guarded disk cleanup for a submitted full snapshot clone.

use reqwest::Method;
use serde::Deserialize;

use crate::client::upid_from;
use crate::guard::valid_name;
use crate::storage::valid_volume_id;
use crate::volume_storage::VolumeOwner;
use crate::{Error, PveClient, Result, Upid, VmidOccupancy};

#[derive(Deserialize)]
struct CloneTask {
    upid: String,
}

#[derive(Deserialize)]
struct LogLine {
    t: String,
}

impl PveClient {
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
        let guests = self.check_volume_owner(&owner).await?;
        // Snapshot destinations can use shared storage. Check guests on every node.
        self.check_disk_references(&owner, &volid, guests, None)
            .await?;
        let task = self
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
