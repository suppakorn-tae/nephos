//! Guarded allocation and deletion of independent local block disks.

use std::collections::BTreeMap;

use reqwest::Method;
use serde_json::Value;

use crate::client::{PveClient, upid_from};
use crate::error::{Error, GuardViolation, Result};
use crate::guard::valid_name;
use crate::occupancy::VmidOccupancy;
use crate::storage::{StorageVolume, valid_volume_id};
use crate::task::Upid;
use crate::types::ResourceEntry;

/// Caller-verified Nephos volume VMID bound to its reserved placement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeOwner {
    pub(crate) vmid: u32,
    pub(crate) node: String,
    pub(crate) storage: String,
}

impl VolumeOwner {
    /// Build from the provider's verified nephos-ipam reservation row with
    /// purpose `volume` and the placement reserved for the same volume.
    /// The provider must keep both reservations valid throughout the operation
    /// and until the deletion task finishes. The client cannot query the database.
    pub fn from_verified_reservation(
        vmid: u32,
        purpose: &str,
        node: &str,
        storage: &str,
    ) -> Result<Self> {
        let valid_location = |name: &str| valid_name(name) && !matches!(name, "." | "..");
        if purpose != "volume"
            || vmid > 999_999_999
            || !valid_location(node)
            || !valid_location(storage)
        {
            return Err(Error::Config("invalid volume reservation".into()));
        }
        Ok(Self {
            vmid,
            node: node.into(),
            storage: storage.into(),
        })
    }

    /// The only disk identity this reservation may allocate or free.
    pub fn volume_id(&self) -> String {
        format!("{}:{}", self.storage, self.filename())
    }

    fn filename(&self) -> String {
        format!("vm-{}-disk-0", self.vmid)
    }

    pub(crate) fn refuse(&self, why: &str) -> Error {
        GuardViolation::NotOwned {
            kind: "volume",
            id: self.volume_id(),
            why: why.into(),
        }
        .into()
    }
}

impl PveClient {
    /// Check for active node tasks associated with a reserved volume VMID.
    /// A read failure must prevent releasing the reservation.
    pub async fn volume_has_active_tasks(&self, owner: &VolumeOwner) -> Result<bool> {
        self.node_has_active_tasks(&owner.node, owner.vmid).await
    }

    /// Allocate one disk for a VMID reserved exclusively for this volume.
    /// The caller must retain that reservation until the disk is freed and its
    /// deletion task completes. Returns the exact volume ID to persist.
    pub async fn create_volume_disk(&self, owner: &VolumeOwner, size_gib: u32) -> Result<String> {
        if size_gib == 0 || size_gib > i32::MAX as u32 {
            return Err(Error::Config("invalid volume size".into()));
        }
        self.check_volume_owner(owner).await?;
        let (node, storage) = (owner.node.as_str(), owner.storage.as_str());
        let volid = owner.volume_id();
        self.check_volume_storage(node, storage).await?;
        if self.find_volume_disk(owner, &volid).await? {
            return Ok(volid);
        }
        let result: String = self
            .send_form(
                Method::POST,
                &["nodes", node, "storage", storage, "content"],
                &[
                    ("vmid", owner.vmid.to_string()),
                    ("filename", owner.filename()),
                    ("size", format!("{size_gib}G")),
                    ("format", "raw".into()),
                ],
            )
            .await?;
        if result != volid {
            return Err(Error::Decode(format!(
                "unexpected allocated volume ID `{result}`"
            )));
        }
        Ok(volid)
    }

    /// Free the exact disk derived from the reservation. Wait for the returned task before
    /// releasing the reserved VMID. An already absent disk returns `None`.
    pub async fn free_volume_disk(&self, owner: &VolumeOwner) -> Result<Option<Upid>> {
        let guests = self.check_volume_owner(owner).await?;
        let (node, storage) = (owner.node.as_str(), owner.storage.as_str());
        let volid = owner.volume_id();
        self.check_volume_storage(node, storage).await?;
        if !self.find_volume_disk(owner, &volid).await? {
            return Ok(None);
        }
        self.check_volume_references(owner, &volid, guests).await?;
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

    pub(crate) async fn check_volume_owner(
        &self,
        owner: &VolumeOwner,
    ) -> Result<Vec<ResourceEntry>> {
        self.guard().check_vmid(owner.vmid)?;
        let guests = self.volume_guests().await?;
        // The inventory is ACL-filtered. nextid also catches guests hidden from it.
        if guests.iter().any(|entry| entry.vm.vmid == Some(owner.vmid))
            || self.vmid_occupancy(owner.vmid).await? == VmidOccupancy::Occupied
        {
            return Err(owner.refuse("the owner VMID is in use by a guest"));
        }
        Ok(guests)
    }

    pub(crate) async fn volume_guests(&self) -> Result<Vec<ResourceEntry>> {
        let mut guests: Vec<ResourceEntry> = self
            .get(&["cluster", "resources"], &[("type", "vm".into())])
            .await?;
        guests.retain(|entry| matches!(entry.kind.as_str(), "qemu" | "lxc"));
        Ok(guests)
    }

    pub(crate) async fn check_volume_references(
        &self,
        owner: &VolumeOwner,
        volid: &str,
        guests: Vec<ResourceEntry>,
    ) -> Result<()> {
        self.check_disk_references(owner, &[volid], guests, Some(&owner.node))
            .await
    }

    pub(crate) async fn check_disk_references(
        &self,
        owner: &VolumeOwner,
        volids: &[&str],
        guests: Vec<ResourceEntry>,
        local_node: Option<&str>,
    ) -> Result<()> {
        let permissions: Value = self
            .get(&["access", "permissions"], &[("path", "/vms".into())])
            .await?;
        // Proxmox reports the propagation flag as the privilege's value.
        // Per-guest NoAccess ACLs are forbidden by the token setup contract.
        if !matches!(permissions["/vms"]["VM.Audit"], Value::Bool(true))
            && permissions["/vms"]["VM.Audit"].as_u64() != Some(1)
        {
            return Err(owner.refuse("the reference scan requires propagated VM.Audit on /vms"));
        }
        // The only unguarded config reads here are for disk references. Guest
        // configs stay inside the client.
        for guest in guests {
            let node = guest
                .vm
                .node
                .ok_or_else(|| owner.refuse("guest inventory is missing a node"))?;
            if local_node.is_some_and(|local| node != local) {
                continue;
            }
            let vmid = guest
                .vm
                .vmid
                .ok_or_else(|| owner.refuse("guest inventory is missing a VMID"))?;
            let vmid = vmid.to_string();
            let path = ["nodes", &node, &guest.kind, &vmid, "config"];
            for current in ["1", "0"] {
                let config: BTreeMap<String, Value> =
                    self.get(&path, &[("current", current.into())]).await?;
                for (_, value) in config.iter().filter(|(key, _)| is_disk_key(key)) {
                    let source = value
                        .as_str()
                        .and_then(disk_source)
                        .ok_or_else(|| owner.refuse("a guest config has an invalid disk entry"))?;
                    // File and RBD linked clones encode their base as a path prefix.
                    if volids.iter().any(|volid| {
                        source == *volid
                            || source
                                .strip_prefix(*volid)
                                .is_some_and(|suffix| suffix.starts_with('/'))
                    }) {
                        return Err(owner.refuse("a guest config references the disk"));
                    }
                }
            }
        }
        Ok(())
    }

    pub(crate) async fn check_volume_storage(&self, node: &str, storage: &str) -> Result<()> {
        if self.supports_volume_storage(node, storage).await? {
            return Ok(());
        }
        Err(Error::Config(format!(
            "storage `{storage}` is not local LVM-thin or ZFS"
        )))
    }

    /// Whether this inventory entry can back an independent local volume.
    pub async fn supports_volume_storage(&self, node: &str, storage: &str) -> Result<bool> {
        if [node, storage]
            .iter()
            .any(|name| !valid_name(name) || matches!(*name, "." | ".."))
        {
            return Err(Error::Config("invalid volume storage location".into()));
        }
        let status: Value = self
            .get(&["nodes", node, "storage", storage, "status"], &[])
            .await?;
        let local = match status.get("shared") {
            None | Some(Value::Bool(false)) => true,
            Some(Value::Number(n)) => n.as_u64() == Some(0),
            _ => false,
        };
        let supported = matches!(
            status.get("type").and_then(Value::as_str),
            Some("lvmthin" | "zfspool")
        );
        Ok(local && supported)
    }

    pub(crate) async fn find_volume_disk(&self, owner: &VolumeOwner, volid: &str) -> Result<bool> {
        let volumes: Vec<StorageVolume> = self
            .storage_content(&owner.node, &owner.storage, None)
            .await?;
        let matches: Vec<_> = volumes.iter().filter(|v| v.volid == volid).collect();
        if matches.iter().any(|v| {
            v.vmid != Some(owner.vmid) || v.content.as_deref().is_some_and(|c| c != "images")
        }) || matches.len() > 1
        {
            return Err(Error::Config(format!(
                "unverified owner or content for `{volid}`"
            )));
        }
        Ok(!matches.is_empty())
    }
}

pub(crate) fn is_disk_key(key: &str) -> bool {
    matches!(key, "rootfs" | "vmstate")
        || [
            "ide", "sata", "scsi", "virtio", "efidisk", "tpmstate", "mp", "unused",
        ]
        .iter()
        .any(|prefix| {
            key.strip_prefix(prefix).is_some_and(|slot| {
                !slot.is_empty() && slot.bytes().all(|byte| byte.is_ascii_digit())
            })
        })
}

pub(crate) fn disk_source(value: &str) -> Option<&str> {
    // Proxmox property strings can use a bare first field or a named source.
    let mut source = None;
    let mut keys = std::collections::BTreeSet::new();
    for (index, field) in value.split(',').enumerate() {
        let candidate = match field.split_once('=') {
            _ if index == 0 && (valid_volume_id(field) || field.starts_with('/')) => field,
            Some(("file" | "volume", source)) => source,
            Some((key, value)) if valid_name(key) && !value.is_empty() => {
                if !keys.insert(key) || value.chars().any(char::is_control) {
                    return None;
                }
                continue;
            }
            None if index == 0 => field,
            _ => return None,
        };
        if source.replace(candidate).is_some() {
            return None;
        }
    }
    source.filter(|source| {
        valid_volume_id(source)
            || matches!(*source, "none" | "cdrom")
            || (source.starts_with('/') && !source.chars().any(char::is_control))
    })
}
