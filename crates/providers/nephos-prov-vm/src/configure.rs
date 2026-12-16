//! The `configure` step as a pure function (VM-01/02/05/11): sizes, CPU, the
//! NIC on the subnet's VNet, the Nephos identity (name, tags, description)
//! and the boot-disk resize.
//!
//! The function compares the requested values with the config it was handed
//! (a fresh read from Proxmox) and returns only the diff. An empty diff means
//! the VM is already configured — that is the idempotency check (ARC-03).

use std::collections::BTreeMap;

use pve_client::{StorageVolume, VmConfigUpdate};

use crate::VmStatus;
use crate::provider::firewall::nic_config;
use crate::spec::VmSpec;

/// What the step needs to compute the diff.
#[derive(Clone, PartialEq, Debug)]
pub struct ConfigureInput<'a> {
    /// The spec to apply.
    pub spec: &'a VmSpec,
    /// The status of the VM (VMID, MAC, subnet VNet).
    pub status: &'a VmStatus,
    /// The resource name (the `name` config key).
    pub name: &'a str,
    /// The resource UUID (tags and `nephos-uid` description).
    pub uid: uuid::Uuid,
    /// The Nephos tag in force on this cluster.
    pub tag: &'a str,
    /// The VNet of the VM's subnet (`subnets.vnet_id`).
    pub vnet_id: &'a str,
    /// The boot disk of the cloned VM as listed by the storage, if readable.
    pub disk: Option<&'a StorageVolume>,
    /// The (freshly read) config of the cloned VM.
    pub config: &'a BTreeMap<String, serde_json::Value>,
}

/// The requested values, as config keys.
pub fn requested(input: &ConfigureInput) -> BTreeMap<String, String> {
    let s = input.spec;
    let mut set = BTreeMap::new();
    set.insert("cores".into(), s.vcpu.to_string());
    // Proxmox's `memory` is MiB.
    set.insert("memory".into(), s.memory_mib.to_string());
    set.insert("cpu".into(), s.cpu_type.as_pve().to_owned());
    // VM-05: vCPU and memory hotplug on, so sizes can grow without a reboot.
    set.insert("hotplug".into(), "1".into());
    if let Some(limit) = s.cpu_limit {
        set.insert("cpulimit".into(), limit.to_string());
    }
    if let Some(units) = s.cpu_units {
        set.insert("cpuunits".into(), units.to_string());
    }
    set.insert("name".into(), input.name.to_owned());
    set.insert("description".into(), format!("nephos-uid-{}", input.uid));
    set.insert(
        "tags".into(),
        format!("{};nephos-uid-{}", input.tag, input.uid),
    );
    set.insert("net0".into(), nic_config(input, false));
    set
}

/// The boot-disk config value that grows `volid` by `grow_gib` GiB. Relative,
/// so a retry that finds the size already reached adds nothing. Shared with
/// the OS-disk rebuild.
pub(crate) fn grow_value(volid: &str, grow_gib: u64) -> String {
    format!("{volid},size=+{grow_gib}G")
}

/// The diff to apply: requested values that differ from the current config,
/// plus a boot-disk grow when the template disk is smaller than requested.
///
/// Returns `None` for the boot-disk key when the current size is unknown;
/// the caller then skips the resize (it still applies the other keys and
/// re-checks the disk on the next pass). A disk that is already as large as
/// requested adds nothing, and a disk that is larger is a [`crate::Error`],
/// not a diff: shrinking a cloned disk is not supported.
pub fn configure_diff(input: &ConfigureInput) -> Option<BTreeMap<String, String>> {
    diff_for(input, requested(input))
}

pub(crate) fn restore_diff(input: &ConfigureInput) -> Option<BTreeMap<String, String>> {
    let mut wanted = requested(input);
    wanted.insert("net0".into(), nic_config(input, true));
    diff_for(input, wanted)
}

fn diff_for(
    input: &ConfigureInput,
    wanted: BTreeMap<String, String>,
) -> Option<BTreeMap<String, String>> {
    let current_get = |key: &str| -> Option<String> {
        input.config.get(key).and_then(|v| match v {
            serde_json::Value::String(s) => Some(s.clone()),
            serde_json::Value::Number(n) => Some(n.to_string()),
            serde_json::Value::Bool(b) => Some(b.to_string()),
            _ => None,
        })
    };
    let mut diff: BTreeMap<String, String> = BTreeMap::new();
    for (key, value) in wanted {
        if current_get(&key).as_deref() != Some(value.as_str()) {
            diff.insert(key, value);
        }
    }
    if let Some(disk) = input.disk
        && let Some(size_bytes) = disk.size
    {
        let current_gib = size_bytes.div_ceil(1 << 30);
        let want = input.spec.boot_disk_gib;
        match want.cmp(&current_gib) {
            std::cmp::Ordering::Greater => {
                // Grow the cloned template disk by the difference only; the
                // relative syntax keeps a retry a no-op once the size holds.
                diff.insert("scsi0".into(), grow_value(&disk.volid, want - current_gib));
            }
            std::cmp::Ordering::Less => return None, // DiskTooSmall, reported by the caller.
            std::cmp::Ordering::Equal => {}
        }
    }
    Some(diff)
}

/// The [`VmConfigUpdate`] a `set_vm_config` call carries; `None` when the
/// boot disk would have to shrink.
pub fn configure_update(input: &ConfigureInput) -> Option<VmConfigUpdate> {
    let diff = configure_diff(input)?;
    let mut update = VmConfigUpdate::new();
    for (key, value) in diff {
        update = update.set(&key, value);
    }
    Some(update)
}

/// Whether the config already matches the spec (no diff, disk not smaller).
pub fn configured(input: &ConfigureInput) -> bool {
    matches!(configure_diff(input), Some(d) if d.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spec::{CpuType, DesiredPower, VmPowerState};
    use pve_client::StorageVolume;

    fn spec() -> VmSpec {
        VmSpec {
            project_id: nephos_core::ids::ProjectId::new(),
            image_build_id: Some(uuid::Uuid::now_v7()),
            subnet_id: uuid::Uuid::now_v7(),
            shape_id: None,
            vcpu: 2,
            memory_mib: 4096,
            boot_disk_gib: 20,
            boot_storage_class_id: uuid::Uuid::now_v7(),
            cpu_type: CpuType::X86_64_V3,
            cpu_limit: None,
            cpu_units: None,
            login_user: "ubuntu".into(),
            password_login: false,
            package_upgrade: true,
            serial_console: true,
            pinned_host_id: None,
            desired_power: DesiredPower::Running,
            backup_schedule: None,
            security_group_ids: Vec::new(),
        }
    }

    fn status() -> VmStatus {
        VmStatus {
            vmid: 10_001,
            host_id: Some(uuid::Uuid::now_v7()),
            boot_storage_id: None,
            mac_address: "02:aa:bb:cc:dd:ee".into(),
            private_ip: Some("172.16.5.2".into()),
            power_state: VmPowerState::default(),
            needs_restart: false,
            pve_task_upid: None,
            uptime: None,
        }
    }

    #[test]
    fn requested_holds_the_documented_values() {
        let s = spec();
        let st = status();
        let uid = uuid::Uuid::now_v7();
        let config = BTreeMap::new();
        let input = ConfigureInput {
            spec: &s,
            status: &st,
            name: "web-1",
            uid,
            tag: "nephos-managed",
            vnet_id: "nxsub1",
            disk: None,
            config: &config,
        };
        let set = requested(&input);
        assert_eq!(set.get("cores").unwrap(), "2");
        assert_eq!(set.get("memory").unwrap(), "4096");
        assert_eq!(set.get("cpu").unwrap(), "x86-64-v3");
        assert_eq!(set.get("hotplug").unwrap(), "1");
        assert_eq!(set.get("name").unwrap(), "web-1");
        assert_eq!(
            set.get("description").unwrap(),
            &format!("nephos-uid-{uid}")
        );
        assert_eq!(
            set.get("tags").unwrap().as_str(),
            &format!("nephos-managed;nephos-uid-{uid}")
        );
        assert_eq!(
            set.get("net0").unwrap().as_str(),
            "vnet=nxsub1,macaddr=02:aa:bb:cc:dd:ee"
        );
        assert!(!set.contains_key("cpulimit"));
        assert!(!set.contains_key("cpuunits"));
    }

    fn disk(size_gib: u64) -> StorageVolume {
        StorageVolume {
            volid: "local-lvm:vm-10001-disk-0".into(),
            format: Some("raw".into()),
            size: Some(size_gib << 30),
            vmid: Some(10_001),
            content: Some("disk".into()),
        }
    }

    #[test]
    fn diff_is_empty_when_the_config_matches() {
        let s = spec();
        let st = status();
        let uid = uuid::Uuid::now_v7();
        let mut config = BTreeMap::new();
        let set = {
            let input = ConfigureInput {
                spec: &s,
                status: &st,
                name: "web-1",
                uid,
                tag: "nephos-managed",
                vnet_id: "nxsub1",
                disk: None,
                config: &config,
            };
            requested(&input)
        };
        for (k, v) in &set {
            config.insert(k.clone(), serde_json::Value::String(v.clone()));
        }
        let done = ConfigureInput {
            spec: &s,
            status: &st,
            name: "web-1",
            uid,
            tag: "nephos-managed",
            vnet_id: "nxsub1",
            disk: None,
            config: &config,
        };
        assert!(configured(&done));
        assert!(configure_update(&done).is_some());
    }

    #[test]
    fn diff_lists_only_the_changed_keys() {
        let s = spec();
        let st = status();
        let uid = uuid::Uuid::now_v7();
        let mut config = BTreeMap::new();
        // Everything at spec values except `cores` (the template had 1).
        let set = {
            let input = ConfigureInput {
                spec: &s,
                status: &st,
                name: "web-1",
                uid,
                tag: "nephos-managed",
                vnet_id: "nxsub1",
                disk: None,
                config: &config,
            };
            requested(&input)
        };
        for (k, v) in &set {
            if k != "cores" {
                config.insert(k.clone(), serde_json::Value::String(v.clone()));
            }
        }
        config.insert("cores".into(), serde_json::Value::String("1".into()));
        let changed = ConfigureInput {
            spec: &s,
            status: &st,
            name: "web-1",
            uid,
            tag: "nephos-managed",
            vnet_id: "nxsub1",
            disk: None,
            config: &config,
        };
        let update = configure_update(&changed).unwrap();
        // Only the cores key is set; nothing deleted.
        let probe = VmConfigUpdate::new().set("cores", "2");
        assert_eq!(update, probe);
    }

    #[test]
    fn disk_grow_is_relative_and_idempotent() {
        let s = spec();
        let st = status();
        let uid = uuid::Uuid::now_v7();
        let config = BTreeMap::new();
        let template_disk = disk(10);
        let before = ConfigureInput {
            spec: &s,
            status: &st,
            name: "web-1",
            uid,
            tag: "nephos-managed",
            vnet_id: "nxsub1",
            disk: Some(&template_disk),
            config: &config,
        };
        let diff = configure_diff(&before).unwrap();
        assert_eq!(
            diff.get("scsi0").unwrap().as_str(),
            "local-lvm:vm-10001-disk-0,size=+10G"
        );

        // After the grow, the same input is a no-op on the disk.
        let grown_disk = disk(20);
        let after = ConfigureInput {
            disk: Some(&grown_disk),
            ..before
        };
        let diff = configure_diff(&after).unwrap();
        assert!(!diff.contains_key("scsi0"), "no second resize");
    }

    #[test]
    fn shrinking_the_disk_is_refused_not_silently_applied() {
        let s = spec();
        let st = status();
        let uid = uuid::Uuid::now_v7();
        let config = BTreeMap::new();
        let big_disk = disk(40);
        let input = ConfigureInput {
            spec: &s,
            status: &st,
            name: "web-1",
            uid,
            tag: "nephos-managed",
            vnet_id: "nxsub1",
            disk: Some(&big_disk),
            config: &config,
        };
        assert!(configure_diff(&input).is_none(), "no update at all");
    }

    #[test]
    fn cpu_limit_and_units_are_optional_keys() {
        let mut s = spec();
        s.cpu_limit = Some(50.5);
        s.cpu_units = Some(100);
        let st = status();
        let uid = uuid::Uuid::now_v7();
        let config = BTreeMap::new();
        let input = ConfigureInput {
            spec: &s,
            status: &st,
            name: "web-1",
            uid,
            tag: "nephos-managed",
            vnet_id: "nxsub1",
            disk: None,
            config: &config,
        };
        let set = requested(&input);
        assert_eq!(set.get("cpulimit").unwrap(), "50.5");
        assert_eq!(set.get("cpuunits").unwrap(), "100");
    }
}
