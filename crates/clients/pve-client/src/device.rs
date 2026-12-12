//! Guarded attach/detach of mapped PCI/USB devices on stopped VMs (DEV-01).
//!
//! A mapped device is attached to a stopped VM by writing a `hostpci<N>` or
//! `usb<N>` config key whose value references the cluster resource mapping
//! (`mapping=<mapping-id>`), exactly as the Proxmox `qm` config format
//! documents for `PUT /nodes/{node}/qemu/{vmid}/config`. A device lives on one
//! host, so attaching it pins the VM to that host: the VM must run on the
//! device's node.

use std::collections::BTreeMap;

use serde_json::Value;

use crate::client::{PveClient, VmConfigUpdate};
use crate::error::{Error, Result};
use crate::mapping::{ResourceKind, ResourceMapping};
use crate::types::PowerState;

const PCI_PREFIX: &str = "hostpci";
/// The highest PCI slot tried before giving up.
const PCI_MAX: u32 = 63;
const USB_PREFIX: &str = "usb";
/// The highest USB slot tried before giving up (machine version >= 7.1
/// allows slots 0..=14).
const USB_MAX: u32 = 14;

impl PveClient {
    /// Attach a mapped PCI/USB device to a stopped Nephos VM.
    ///
    /// Refuses a VM that is not a Nephos guest (the guard runs before any
    /// mutating request), a running VM (Proxmox only changes `hostpci`/`usb`
    /// when the VM is stopped) and a VM on a different node than the device
    /// (a device pins its VM to its host). Returns `true` when the config
    /// changed and `false` when the device was already attached (idempotent).
    pub async fn attach_device(&self, vmid: u32, mapping: &ResourceMapping) -> Result<bool> {
        let vm = self.require_vm(vmid).await?;
        if self.vm_status(vmid).await?.power() != PowerState::Stopped {
            return Err(Error::Config(
                "the VM must be stopped before a device can be attached".into(),
            ));
        }
        if vm.node != mapping.node {
            return Err(Error::Config(format!(
                "device {id} is mapped to host {node} but the VM runs on {vm_node}",
                id = mapping.id,
                node = mapping.node,
                vm_node = vm.node,
            )));
        }
        let (prefix, slots) = device_slots(mapping.kind);
        if device_is_attached(&vm.config, prefix, mapping) {
            return Ok(false);
        }
        let key = free_device_slot(&vm.config, prefix, slots)?;
        let value = format!("mapping={}", mapping.id);
        self.put_config(&vm, &VmConfigUpdate::new().set(&key, value))
            .await?;
        Ok(true)
    }

    /// Detach a mapped PCI/USB device from a stopped Nephos VM.
    ///
    /// Refuses a VM that is not a Nephos guest and a running VM. Returns
    /// `true` when the config changed and `false` when the device was not
    /// attached (idempotent).
    pub async fn detach_device(&self, vmid: u32, mapping: &ResourceMapping) -> Result<bool> {
        let vm = self.require_vm(vmid).await?;
        if self.vm_status(vmid).await?.power() != PowerState::Stopped {
            return Err(Error::Config(
                "the VM must be stopped before a device can be detached".into(),
            ));
        }
        let (prefix, _slots) = device_slots(mapping.kind);
        let Some(key) = find_device_slot(&vm.config, prefix, mapping) else {
            return Ok(false);
        };
        self.put_config(&vm, &VmConfigUpdate::new().delete(&key))
            .await?;
        Ok(true)
    }
}

/// The config-key prefix and the slot range a device kind uses.
fn device_slots(kind: ResourceKind) -> (&'static str, std::ops::RangeInclusive<u32>) {
    match kind {
        ResourceKind::Pci => (PCI_PREFIX, 0..=PCI_MAX),
        ResourceKind::Usb => (USB_PREFIX, 0..=USB_MAX),
    }
}

/// The first free `${prefix}${slot}` key in `config`, or an error when none.
fn free_device_slot(
    config: &BTreeMap<String, Value>,
    prefix: &str,
    slots: std::ops::RangeInclusive<u32>,
) -> Result<String> {
    for slot in slots {
        let key = format!("{prefix}{slot}");
        if !config.contains_key(&key) {
            return Ok(key);
        }
    }
    Err(Error::Config(format!(
        "no free {prefix} slot for a mapped device"
    )))
}

/// True when `config` already references `mapping` under a `${prefix}${slot}` key.
fn device_is_attached(
    config: &BTreeMap<String, Value>,
    prefix: &str,
    mapping: &ResourceMapping,
) -> bool {
    let want = format!("mapping={}", mapping.id);
    device_entries(config, prefix).any(|(_, value)| value.split(',').any(|segment| segment == want))
}

/// The slot holding `mapping`, if any.
fn find_device_slot(
    config: &BTreeMap<String, Value>,
    prefix: &str,
    mapping: &ResourceMapping,
) -> Option<String> {
    let want = format!("mapping={}", mapping.id);
    device_entries(config, prefix).find_map(|(key, value)| {
        value
            .split(',')
            .any(|segment| segment == want)
            .then_some(key)
    })
}

/// The `(${prefix}${slot}, value)` pairs present in `config`.
fn device_entries<'a>(
    config: &'a BTreeMap<String, Value>,
    prefix: &'a str,
) -> impl Iterator<Item = (String, &'a str)> + 'a {
    config.iter().filter_map(move |(key, value)| {
        let rest = key.strip_prefix(prefix)?;
        if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let text = value.as_str()?;
        Some((key.clone(), text))
    })
}
