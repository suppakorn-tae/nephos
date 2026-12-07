//! Cloud-init generation (VM-01): the keys the provider sets on Proxmox, as a
//! pure function of the spec, so a retry computes the same values (ARC-03).
//!
//! The address itself is not part of cloud-init: the gateway's dnsmasq serves
//! DHCP with a reservation for the VM's MAC (AD-06), so `ipconfig0=dhcp` and
//! `nameserver` points at the gateway, which also answers DNS for
//! `<name>.<vpc>.internal` (ARC-09).

use std::collections::BTreeMap;
use std::net::Ipv4Addr;

use pve_client::{Vm, VmConfigUpdate};

/// What cloud-init needs to know; every field comes from the spec or the
/// subnet/VPC rows, so it is fixed for the life of the VM.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct CloudInitInput {
    /// The login user (KEY-01).
    pub login_user: String,
    /// The public keys placed in the VM (`vm_ssh_keys`), in stored order.
    pub ssh_keys: Vec<String>,
    /// The guest hostname: the resource name.
    pub hostname: String,
    /// The nameserver: the subnet gateway (`.1`).
    pub nameserver: Option<Ipv4Addr>,
    /// The search domain: `<vpc-name>.internal`.
    pub search_domain: Option<String>,
    /// Install pending security updates on first boot (IMG-13).
    pub package_upgrade: bool,
    /// A serial console (VM-07).
    pub serial_console: bool,
}

/// The config keys cloud-init sets, plus the keys to remove.
///
/// Pure: the same input gives the same output, and the output is stable text
/// (a retry sees an empty diff, which is what makes the step idempotent).
pub fn cloud_init(input: &CloudInitInput) -> (BTreeMap<String, String>, Vec<String>) {
    let mut set = BTreeMap::new();
    set.insert("ciuser".into(), input.login_user.clone());
    if !input.ssh_keys.is_empty() {
        set.insert("sshkeys".into(), input.ssh_keys.join(" "));
    }
    // The gateway reserves this MAC's address (AD-06); the guest must ask
    // for DHCP, never a static address.
    set.insert("ipconfig0".into(), "dhcp".into());
    if let Some(ns) = input.nameserver {
        set.insert("nameserver".into(), ns.to_string());
    }
    set.insert("hostname".into(), input.hostname.clone());
    if let Some(domain) = &input.search_domain {
        set.insert("searchdomain".into(), domain.clone());
    }
    set.insert(
        "ciupgrade".into(),
        if input.package_upgrade { "1" } else { "0" }.into(),
    );
    let mut delete = Vec::new();
    if input.serial_console {
        set.insert("serial0".into(), "socket".into());
    } else {
        delete.push("serial0".into());
    }
    (set, delete)
}

/// The [`VmConfigUpdate`] a `set_vm_config` call carries.
pub fn cloud_init_update(input: &CloudInitInput) -> VmConfigUpdate {
    let (set, delete) = cloud_init(input);
    let mut update = VmConfigUpdate::new();
    for (key, value) in set {
        update = update.set(&key, value);
    }
    for key in delete {
        update = update.delete(&key);
    }
    update
}

/// Whether the (freshly read) VM config already carries the requested
/// cloud-init: every key is set to the same text and every removal is done.
pub fn cloud_init_applied(input: &CloudInitInput, vm: &Vm) -> bool {
    let (set, delete) = cloud_init(input);
    set.iter()
        .all(|(key, value)| vm.config_str(key).as_deref() == Some(value.as_str()))
        && delete.iter().all(|key| !vm.config.contains_key(key))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::net::Ipv4Addr;

    fn input() -> CloudInitInput {
        CloudInitInput {
            login_user: "ubuntu".into(),
            ssh_keys: vec![
                "ssh-ed25519 AAAA test@nephos".into(),
                "ssh-rsa BBBB other@nephos".into(),
            ],
            hostname: "web-1".into(),
            nameserver: Some(Ipv4Addr::new(172, 16, 5, 1)),
            search_domain: Some("vpc-1.internal".into()),
            package_upgrade: true,
            serial_console: true,
        }
    }

    #[test]
    fn generates_the_documented_keys() {
        let (set, delete) = cloud_init(&input());
        assert_eq!(set.get("ciuser").unwrap(), "ubuntu");
        assert_eq!(
            set.get("sshkeys").unwrap().as_str(),
            "ssh-ed25519 AAAA test@nephos ssh-rsa BBBB other@nephos"
        );
        assert_eq!(set.get("ipconfig0").unwrap(), "dhcp");
        assert_eq!(set.get("nameserver").unwrap(), "172.16.5.1");
        assert_eq!(set.get("hostname").unwrap(), "web-1");
        assert_eq!(set.get("searchdomain").unwrap(), "vpc-1.internal");
        assert_eq!(set.get("ciupgrade").unwrap(), "1");
        assert_eq!(set.get("serial0").unwrap(), "socket");
        assert!(delete.is_empty());
    }

    #[test]
    fn optional_fields_are_omitted_or_removed() {
        let mut i = input();
        i.ssh_keys = Vec::new();
        i.nameserver = None;
        i.search_domain = None;
        i.package_upgrade = false;
        i.serial_console = false;
        let (set, delete) = cloud_init(&i);
        assert!(!set.contains_key("sshkeys"));
        assert!(!set.contains_key("nameserver"));
        assert!(!set.contains_key("searchdomain"));
        assert_eq!(set.get("ciupgrade").unwrap(), "0");
        assert_eq!(delete, vec!["serial0".to_owned()]);
        assert!(!set.contains_key("serial0"));
    }

    fn vm_with(extra: &[(&str, &str)]) -> Vm {
        let mut config: BTreeMap<String, serde_json::Value> = BTreeMap::new();
        for (k, v) in extra {
            config.insert(k.to_string(), serde_json::Value::String(v.to_string()));
        }
        Vm {
            vmid: 10_001,
            node: "node-1".into(),
            tags: "nephos-managed".into(),
            config,
        }
    }

    #[test]
    fn applied_detects_full_and_partial_matches() {
        let i = input();
        let (set, _delete) = cloud_init(&i);
        let mut all = vm_with(&[]);
        for (k, v) in &set {
            all.config
                .insert(k.clone(), serde_json::Value::String(v.clone()));
        }
        assert!(cloud_init_applied(&i, &all), "everything matches");

        // One key off: not applied.
        let mut off = all.clone();
        off.config
            .insert("ciupgrade".into(), serde_json::Value::String("0".into()));
        assert!(!cloud_init_applied(&i, &off), "a changed key is a diff");

        // A deletion not done: not applied.
        let mut i2 = input();
        i2.serial_console = false;
        let (_, del2) = cloud_init(&i2);
        assert_eq!(del2, vec!["serial0".to_owned()]);
        assert!(
            !cloud_init_applied(&i2, &all),
            "serial0 still set: not applied"
        );
        let mut no_serial = all.clone();
        no_serial.config.remove("serial0");
        assert!(cloud_init_applied(&i2, &no_serial));
    }

    #[test]
    fn update_is_idempotent_text() {
        let (a1, d1) = cloud_init(&input());
        let (a2, d2) = cloud_init(&input());
        assert_eq!(a1, a2);
        assert_eq!(d1, d2);
        // VmConfigUpdate is the same on both calls.
        let u1 = cloud_init_update(&input());
        let u2 = cloud_init_update(&input());
        assert_eq!(u1, u2);
    }
}
