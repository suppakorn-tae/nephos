//! Guarded attachment, detachment and growth of independently owned disks.

use std::collections::BTreeMap;

use reqwest::Method;
use serde_json::Value;

use crate::client::{PveClient, upid_from};
use crate::error::{Error, Result};
use crate::task::Upid;
use crate::types::Vm;
use crate::volume_storage::{VolumeOwner, disk_source, is_disk_key};

impl PveClient {
    async fn volume_vm(&self, owner: &VolumeOwner, vmid: u32, slot: u8) -> Result<Vm> {
        if !(1..=30).contains(&slot) {
            return Err(Error::Config("volume slot must be scsi1..30".into()));
        }
        let guests = self.check_volume_owner(owner).await?;
        let vm = self.require_vm(vmid).await?;
        if vm.node != owner.node {
            return Err(owner.refuse("guest is not on the volume node"));
        }
        self.check_volume_storage(&owner.node, &owner.storage)
            .await?;
        if !self.find_volume_disk(owner, &owner.volume_id()).await? {
            return Err(owner.refuse("volume does not exist"));
        }
        // The target is checked separately, including both its current and
        // pending config; all other guests must have no reference at all.
        self.check_volume_references(
            owner,
            &owner.volume_id(),
            guests
                .into_iter()
                .filter(|g| {
                    !(g.kind == "qemu"
                        && g.vm.vmid == Some(vmid)
                        && g.vm.node.as_deref() == Some(&owner.node))
                })
                .collect(),
        )
        .await?;
        if !vm
            .config
            .get("digest")
            .and_then(Value::as_str)
            .is_some_and(|d| !d.is_empty())
        {
            return Err(owner.refuse("guest config has no digest"));
        }
        Ok(vm)
    }

    async fn checked_configs(
        &self,
        owner: &VolumeOwner,
        vm: &Vm,
        slot: u8,
        allow_unused: bool,
    ) -> Result<Option<String>> {
        let path = ["nodes", &vm.node, "qemu", &vm.vmid.to_string(), "config"];
        let current: BTreeMap<String, Value> = self.get(&path, &[("current", "1".into())]).await?;
        let pending_disks: BTreeMap<_, _> =
            vm.config.iter().filter(|(k, _)| is_disk_key(k)).collect();
        let current_disks: BTreeMap<_, _> =
            current.iter().filter(|(k, _)| is_disk_key(k)).collect();
        if pending_disks != current_disks {
            return Err(owner.refuse("guest has pending disk changes"));
        }
        let key = format!("scsi{slot}");
        let volid = owner.volume_id();
        let mut reference = None;
        for (k, v) in current_disks {
            let source = v
                .as_str()
                .and_then(disk_source)
                .ok_or_else(|| owner.refuse("invalid guest disk entry"))?;
            if source == volid {
                if (k != &key && !(allow_unused && k.starts_with("unused")))
                    || reference.replace(k).is_some()
                {
                    return Err(owner.refuse("volume is referenced in another slot"));
                }
            } else if k == &key {
                return Err(owner.refuse("slot holds a different disk"));
            }
        }
        Ok(reference.cloned())
    }

    /// Attach the reserved volume to a free SCSI slot. `serial` is the stable
    /// short serial chosen by the caller; callers must serialize volume operations.
    pub async fn attach_volume_disk(
        &self,
        owner: &VolumeOwner,
        vmid: u32,
        slot: u8,
        serial: &str,
    ) -> Result<bool> {
        if serial.is_empty()
            || serial.len() > 20
            || !serial
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return Err(Error::Config("invalid disk serial".into()));
        }
        let vm = self.volume_vm(owner, vmid, slot).await?;
        let present = self.checked_configs(owner, &vm, slot, false).await?;
        let key = format!("scsi{slot}");
        for (k, value) in vm.config.iter().filter(|(k, _)| is_disk_key(k)) {
            if k != &key
                && value
                    .as_str()
                    .is_some_and(|v| v.split(',').any(|p| p == format!("serial={serial}")))
            {
                return Err(owner.refuse("disk serial already used"));
            }
        }
        if present.is_some() {
            let value = vm
                .config
                .get(&key)
                .and_then(Value::as_str)
                .unwrap_or_default();
            if !value.split(',').any(|p| p == format!("serial={serial}")) {
                return Err(owner.refuse("attached disk serial differs"));
            }
            return Ok(false);
        }
        self.put_config(
            &vm,
            &crate::client::VmConfigUpdate::new()
                .set(&key, format!("{},serial={serial}", owner.volume_id())),
        )
        .await?;
        Ok(true)
    }

    /// Detach without freeing storage. A repeated detach is a no-op.
    pub async fn detach_volume_disk(
        &self,
        owner: &VolumeOwner,
        vmid: u32,
        slot: u8,
    ) -> Result<bool> {
        self.detach_volume(owner, vmid, slot, true).await
    }

    /// Unplug a foreign-owned disk before destroying this VM. A single
    /// unused reference on this VM is allowed and left for Proxmox destroy.
    pub async fn detach_volume_disk_for_vm_delete(
        &self,
        owner: &VolumeOwner,
        vmid: u32,
        slot: u8,
    ) -> Result<()> {
        if self.detach_volume(owner, vmid, slot, false).await? {
            let vm = self.require_vm(vmid).await?;
            if vm.node != owner.node
                || self
                    .checked_configs(owner, &vm, slot, true)
                    .await?
                    .is_some_and(|key| !key.starts_with("unused"))
            {
                return Err(owner.refuse("guest location or disk detach could not be confirmed"));
            }
        }
        Ok(())
    }

    async fn detach_volume(
        &self,
        owner: &VolumeOwner,
        vmid: u32,
        slot: u8,
        clear_unused: bool,
    ) -> Result<bool> {
        if owner.vmid == vmid {
            return Err(owner.refuse("the disk must be owned independently of the guest"));
        }
        let vm = self.volume_vm(owner, vmid, slot).await?;
        let Some(key) = self.checked_configs(owner, &vm, slot, true).await? else {
            return Ok(false);
        };
        // Proxmox removes only the config entry for an unused foreign-owned
        // disk. The guard verified its sole reference and independent owner.
        if !clear_unused && key.starts_with("unused") {
            return Ok(false);
        }
        self.put_config(&vm, &crate::client::VmConfigUpdate::new().delete(&key))
            .await?;
        Ok(true)
    }

    /// Confirm an independently owned disk still exists after guest destruction.
    pub async fn volume_disk_exists(&self, owner: &VolumeOwner) -> Result<bool> {
        self.guard().check_vmid(owner.vmid)?;
        self.check_volume_storage(&owner.node, &owner.storage)
            .await?;
        self.find_volume_disk(owner, &owner.volume_id()).await
    }

    /// Read the exact backing disk size in bytes under the owner and storage guards.
    pub async fn volume_disk_size(&self, owner: &VolumeOwner) -> Result<u64> {
        self.check_volume_owner(owner).await?;
        self.check_volume_storage(&owner.node, &owner.storage)
            .await?;
        self.read_volume_disk_size(owner).await
    }

    async fn read_volume_disk_size(&self, owner: &VolumeOwner) -> Result<u64> {
        let volumes = self
            .storage_content(&owner.node, &owner.storage, None)
            .await?;
        let matches: Vec<_> = volumes
            .iter()
            .filter(|v| v.volid == owner.volume_id())
            .collect();
        match matches.as_slice() {
            [volume]
                if volume.vmid == Some(owner.vmid)
                    && volume.content.as_deref().is_none_or(|c| c == "images") =>
            {
                volume.size
            }
            _ => None,
        }
        .filter(|&size| size > 0)
        .ok_or_else(|| owner.refuse("volume size or owner is unverified"))
    }

    /// Grow the exact attached disk to an absolute GiB size. The caller must
    /// store and wait for the returned task before performing another operation.
    pub async fn resize_volume_disk(
        &self,
        owner: &VolumeOwner,
        vmid: u32,
        slot: u8,
        size_gib: u32,
    ) -> Result<Upid> {
        if size_gib == 0 || size_gib > i32::MAX as u32 {
            return Err(Error::Config("invalid volume size".into()));
        }
        let vm = self.volume_vm(owner, vmid, slot).await?;
        if self
            .checked_configs(owner, &vm, slot, false)
            .await?
            .is_none()
        {
            return Err(owner.refuse("volume is not attached"));
        }
        let size = self.read_volume_disk_size(owner).await?;
        if u64::from(size_gib) * 1024 * 1024 * 1024 <= size {
            return Err(owner.refuse("resize must grow the volume"));
        }
        let digest = vm
            .config
            .get("digest")
            .and_then(Value::as_str)
            .ok_or_else(|| owner.refuse("guest config has no digest"))?;
        let result = self
            .send(
                Method::PUT,
                &["nodes", &vm.node, "qemu", &vmid.to_string(), "resize"],
                &[],
                &[
                    ("disk", format!("scsi{slot}")),
                    ("size", format!("{size_gib}G")),
                    ("digest", digest.into()),
                ],
            )
            .await?;
        upid_from(&result)
    }
}
