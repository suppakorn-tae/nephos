//! Replacing the OS disk of a Nephos VM in place (IMG-12): the boot disk is
//! swapped for a fresh import of a template's boot disk, the old disk becomes
//! an `unusedN` entry, and that one entry can then be freed.
//!
//! Both calls are retry-safe (ARC-03) and guarded (ISO-01/02): the VM must be
//! a Nephos VM, nothing is sent while the VM is locked or has tasks running,
//! and the config `digest` makes Proxmox refuse the write if the config
//! changed since it was read.

use reqwest::Method;
use serde_json::Value;

use crate::client::{PveClient, upid_from};
use crate::create::import_disk_value;
use crate::error::{Error, GuardViolation, Result};
use crate::guard::valid_name;
use crate::storage::valid_volume_id;
use crate::task::Upid;
use crate::types::{PowerState, Vm};
use crate::volume_storage::{disk_source, is_disk_key};

/// The boot disk of a VM: its config key (`scsi0`) and volume ID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootDisk {
    /// The config key that holds the disk.
    pub key: String,
    /// The volume ID, for example `local-lvm:vm-10001-disk-0`.
    pub volid: String,
}

/// The boot disk named by the `boot` order (`order=scsi0;net0`), or `scsi0`
/// when the config has no order. `None` when that key holds no volume.
fn boot_disk_of(vm: &Vm) -> Option<BootDisk> {
    let order = vm.config_str("boot").unwrap_or_default();
    let key = order
        .strip_prefix("order=")
        .into_iter()
        .flat_map(|list| list.split(';'))
        .find(|key| {
            ["ide", "sata", "scsi", "virtio"]
                .iter()
                .any(|prefix| key.starts_with(prefix))
                && is_disk_key(key)
        })
        .unwrap_or("scsi0");
    let value = vm.config_str(key)?;
    Some(BootDisk {
        key: key.to_owned(),
        volid: disk_source(&value)?.to_owned(),
    })
}

/// Whether `volid` is a disk this VMID owns (`<storage>:vm-<vmid>-disk-<n>`):
/// the only kind of volume a rebuild moves or frees.
fn owned_by(volid: &str, vmid: u32) -> bool {
    volid
        .split_once(':')
        .and_then(|(_, name)| name.strip_prefix(&format!("vm-{vmid}-disk-")))
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

impl PveClient {
    /// The boot disk of a Nephos VM, from a fresh guarded read.
    pub async fn boot_disk(&self, vmid: u32) -> Result<Option<BootDisk>> {
        Ok(boot_disk_of(&self.require_vm(vmid).await?))
    }

    /// Replace the boot disk with a fresh import of the boot disk of template
    /// `template_vmid`, on `storage`: `<key>=<storage>:0,import-from=<volid>`.
    /// Proxmox keeps the old disk as an `unusedN` entry.
    ///
    /// `expected_old_volid` is the boot disk the caller recorded before any
    /// change. Retry-safe: when the live boot disk is no longer that volume
    /// the swap already happened and nothing is sent (`None`). Otherwise the
    /// task to wait for, or `None` when Proxmox finished at once. Refused
    /// (nothing sent) when the VM is not stopped or is locked, has a task
    /// running, the old disk is not owned by this VMID, or the source is not
    /// the boot disk of a Nephos template.
    pub async fn replace_boot_disk(
        &self,
        vmid: u32,
        expected_old_volid: &str,
        template_vmid: u32,
        storage: &str,
    ) -> Result<Option<Upid>> {
        let vm = self.require_vm(vmid).await?;
        let Some(current) = boot_disk_of(&vm) else {
            return Err(Error::Config(format!("VM {vmid} has no boot disk")));
        };
        if current.volid != expected_old_volid {
            return Ok(None);
        }
        if !valid_name(storage) || !owned_by(&current.volid, vmid) {
            return Err(refuse(vmid, &current.volid, "not a disk of this VM"));
        }
        self.check_idle(&vm).await?;
        let source = self.template_boot_volume(template_vmid, vmid).await?;
        let digest = digest_of(&vm)?;
        let result = self
            .send(
                Method::PUT,
                &["nodes", &vm.node, "qemu", &vmid.to_string(), "config"],
                &[],
                &[
                    (current.key.as_str(), import_disk_value(storage, &source)),
                    ("digest", digest),
                ],
            )
            .await?;
        task_of(&result)
    }

    /// Free the old OS disk after a swap: remove the `unusedN` entry that
    /// holds exactly `volid`, which makes Proxmox free the volume. Returns the
    /// task to wait for, or `None` when Proxmox finished at once or no `unused`
    /// entry holds the volume (already gone: retry-safe). A second call tells
    /// which: it sends nothing once the entry is gone.
    ///
    /// Only that one entry is touched. Refused (nothing sent) when the volume
    /// is still referenced by any other key, such as the boot disk or a data
    /// volume, when it is not a disk of this VMID, or when the VM is locked or
    /// has a task running.
    pub async fn delete_unused_volume(&self, vmid: u32, volid: &str) -> Result<Option<Upid>> {
        if !valid_volume_id(volid) || !owned_by(volid, vmid) {
            return Err(refuse(vmid, volid, "not a disk of this VM"));
        }
        let vm = self.require_vm(vmid).await?;
        let mut unused = None;
        for (key, value) in vm.config.iter().filter(|(key, _)| is_disk_key(key)) {
            let Some(source) = value.as_str().and_then(disk_source) else {
                continue;
            };
            if source != volid {
                continue;
            }
            if !key.starts_with("unused") || unused.replace(key).is_some() {
                return Err(refuse(vmid, volid, "still referenced by another disk key"));
            }
        }
        let Some(key) = unused else {
            return Ok(None);
        };
        self.check_idle(&vm).await?;
        let digest = digest_of(&vm)?;
        let result = self
            .send(
                Method::PUT,
                &["nodes", &vm.node, "qemu", &vmid.to_string(), "config"],
                &[],
                &[("delete", key.clone()), ("digest", digest)],
            )
            .await?;
        task_of(&result)
    }

    /// Grow the boot disk `key` of a Nephos VM to `size_gib` GiB in total
    /// (`PUT .../resize`, absolute size, so a repeat ends at the same size).
    /// `key` must be the VM's boot disk. Returns the task to wait for, or
    /// `None` when Proxmox finished at once. Refused (nothing sent) for any
    /// other disk, for a VM with a lock or a running task, or without a digest.
    /// Proxmox itself refuses a size below the current one.
    pub async fn resize_boot_disk(
        &self,
        vmid: u32,
        key: &str,
        size_gib: u32,
    ) -> Result<Option<Upid>> {
        if size_gib == 0 || size_gib > i32::MAX as u32 {
            return Err(Error::Config("invalid disk size".into()));
        }
        let vm = self.require_vm(vmid).await?;
        if boot_disk_of(&vm).is_none_or(|disk| disk.key != key) {
            return Err(refuse(vmid, key, "not the boot disk of this VM"));
        }
        let status = self.vm_status(vmid).await?;
        if let Some(lock) = status.lock.or_else(|| vm.config_str("lock")) {
            return Err(Error::Locked { vmid, lock });
        }
        if self.node_has_active_vm_mutations(&vm.node, vm.vmid).await? {
            return Err(Error::Locked {
                vmid,
                lock: "active task".into(),
            });
        }
        let digest = digest_of(&vm)?;
        let result = self
            .send(
                Method::PUT,
                &["nodes", &vm.node, "qemu", &vmid.to_string(), "resize"],
                &[],
                &[
                    ("disk", key.to_owned()),
                    ("size", format!("{size_gib}G")),
                    ("digest", digest),
                ],
            )
            .await?;
        task_of(&result)
    }

    /// Write the VM's cloud-init drive again from its config
    /// (`PUT .../cloudinit`), so the guest runs first-boot configuration
    /// (user, keys, hostname, network) on its next boot. Retry-safe: the drive
    /// is rebuilt from the same config every time. Refused while the VM has a
    /// task running or is locked.
    pub async fn regenerate_cloudinit(&self, vmid: u32) -> Result<()> {
        let vm = self.require_vm(vmid).await?;
        let status = self.vm_status(vmid).await?;
        if let Some(lock) = status.lock.or_else(|| vm.config_str("lock")) {
            return Err(Error::Locked { vmid, lock });
        }
        self.send(
            Method::PUT,
            &["nodes", &vm.node, "qemu", &vmid.to_string(), "cloudinit"],
            &[],
            &[],
        )
        .await?;
        Ok(())
    }

    /// The volume ID of a Nephos template's boot disk.
    async fn template_boot_volume(&self, template_vmid: u32, vmid: u32) -> Result<String> {
        if template_vmid == vmid {
            return Err(refuse(vmid, "", "a VM cannot be its own template"));
        }
        let template = self.require_vm(template_vmid).await?;
        if template.config_str("template").as_deref() != Some("1") {
            return Err(refuse(template_vmid, "", "the source is not a template"));
        }
        match boot_disk_of(&template) {
            Some(disk) if valid_volume_id(&disk.volid) => Ok(disk.volid),
            _ => Err(refuse(template_vmid, "", "the template has no boot disk")),
        }
    }

    /// Stopped, unlocked and with no task running: the VM is safe to change.
    async fn check_idle(&self, vm: &Vm) -> Result<()> {
        let status = self.vm_status(vm.vmid).await?;
        if let Some(lock) = status.lock.clone().or_else(|| vm.config_str("lock")) {
            return Err(Error::Locked {
                vmid: vm.vmid,
                lock,
            });
        }
        if status.power() != PowerState::Stopped {
            return Err(Error::NotStopped { vmid: vm.vmid });
        }
        if self.node_has_active_vm_mutations(&vm.node, vm.vmid).await? {
            return Err(Error::Locked {
                vmid: vm.vmid,
                lock: "active task".into(),
            });
        }
        Ok(())
    }
}

fn refuse(vmid: u32, volid: &str, why: &str) -> Error {
    GuardViolation::NotOwned {
        kind: "volume",
        id: if volid.is_empty() {
            vmid.to_string()
        } else {
            volid.to_owned()
        },
        why: why.into(),
    }
    .into()
}

fn digest_of(vm: &Vm) -> Result<String> {
    match vm.config.get("digest") {
        Some(Value::String(d)) if !d.is_empty() => Ok(d.clone()),
        _ => Err(Error::Decode("guest config has no digest".into())),
    }
}

/// The task a config write returned, if it returned one.
fn task_of(result: &Value) -> Result<Option<Upid>> {
    if result.is_null() {
        return Ok(None);
    }
    upid_from(result).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::BTreeMap;

    fn vm(config: Value) -> Vm {
        let config: BTreeMap<String, Value> = serde_json::from_value(config).unwrap();
        Vm {
            vmid: 10001,
            node: "node-1".into(),
            tags: String::new(),
            config,
        }
    }

    #[test]
    fn the_boot_disk_follows_the_boot_order() {
        let v = vm(json!({
            "boot": "order=scsi1;net0",
            "scsi0": "local-lvm:vm-10001-disk-0,size=10G",
            "scsi1": "local-lvm:vm-10001-disk-1,size=20G",
        }));
        let disk = boot_disk_of(&v).unwrap();
        assert_eq!(disk.key, "scsi1");
        assert_eq!(disk.volid, "local-lvm:vm-10001-disk-1");
        let v = vm(json!({"scsi0": "local-lvm:vm-10001-disk-0,size=10G"}));
        assert_eq!(boot_disk_of(&v).unwrap().key, "scsi0");
        assert!(boot_disk_of(&vm(json!({"boot": "order=net0"}))).is_none());
    }

    #[test]
    fn only_disks_of_the_vmid_are_owned() {
        assert!(owned_by("local-lvm:vm-10001-disk-0", 10001));
        assert!(owned_by("local-lvm:vm-10001-disk-12", 10001));
        assert!(!owned_by("local-lvm:vm-10002-disk-0", 10001));
        assert!(!owned_by("local-lvm:vm-100010-disk-0", 10001));
        assert!(!owned_by("local-lvm:base-9001-disk-0", 10001));
        assert!(!owned_by("local-lvm:vm-10001-disk-", 10001));
        assert!(!owned_by("local-lvm:vm-10001-disk-0x", 10001));
    }

    #[test]
    fn a_config_write_answers_a_task_or_nothing() {
        assert!(task_of(&Value::Null).unwrap().is_none());
        let upid = "UPID:node-1:0003A2F1:00F4B5C2:6750A1B3:qmconfig:10001:nephos@pve!panel:";
        assert!(task_of(&json!(upid)).unwrap().is_some());
        assert!(task_of(&json!(7)).is_err());
    }
}
