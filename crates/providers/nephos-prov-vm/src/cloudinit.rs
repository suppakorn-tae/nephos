//! Cloud-init generation (VM-01): the keys the provider sets on Proxmox, as a
//! pure function of the spec, so a retry computes the same values (ARC-03).
//!
//! The address itself is not part of cloud-init: the gateway's dnsmasq serves
//! DHCP with a reservation for the VM's MAC (AD-06), so `ipconfig0=ip=dhcp` and
//! `nameserver` points at the gateway, which also answers DNS for
//! `<name>.<vpc>.internal` (ARC-09).

use std::collections::BTreeMap;
use std::net::Ipv4Addr;

use nephos_core::addon::Scripts;
use pve_client::{Vm, VmConfigUpdate};

mod addons;

pub use addons::addon_vendor_data_for_vm;
pub(crate) use addons::{addon_vendor_snippet, clear_addon_snippet, queue_addon_snippet};

pub(crate) const TAILSCALE_STORAGE: &str = "nephos-snippets";
pub(crate) const TAILSCALE_VOLUME: &str = "nephos-snippets:snippets/tailscale-vendor.yaml";

/// One validated manifest's scripts and the guest account chosen to run them.
pub struct CloudInitAddon<'a> {
    pub scripts: &'a Scripts,
    pub version: &'a str,
    pub run_as: &'a str,
}

/// Extends vendor data with the ordered add-on scripts, leaving the generated
/// user, network and metadata intact. The caller must stage this data before
/// setting `cicustom` and starting the VM.
pub fn addon_vendor_data(
    input: &CloudInitInput,
    addons: &[CloudInitAddon<'_>],
) -> serde_json::Result<Option<String>> {
    render_addon_vendor_data(input.install_tailscale, addons)
}

fn render_addon_vendor_data(
    install_tailscale: bool,
    addons: &[CloudInitAddon<'_>],
) -> serde_json::Result<Option<String>> {
    if addons.is_empty() {
        return Ok(None);
    }
    let mut data = if install_tailscale {
        include_str!("tailscale-vendor.yaml").to_owned()
    } else {
        "#cloud-config\nruncmd:\n".to_owned()
    };
    let mut install_script = String::new();
    for addon in addons {
        let account = shell_word(addon.run_as);
        let version = shell_word(&format!("NEPHOS_ADDON_VERSION={}", addon.version));
        for script in std::iter::once(&addon.scripts.install).chain(&addon.scripts.verify) {
            install_script.push_str(&format!(
                "runuser --user {account} -- env {version} bash -ec {}\n",
                shell_word(script)
            ));
        }
    }
    // JSON arrays are valid YAML flow sequences. One shell exits on a failed
    // install or verify before it reaches dependent add-ons.
    let command = serde_json::to_string(&["sh", "-ec", &install_script])?;
    data.push_str("  - ");
    data.push_str(&command);
    data.push('\n');
    Ok(Some(data))
}

fn shell_word(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// A salted SHA-512 crypt hash of the login password (KEY-04). Its `Debug`
/// output is redacted so it never reaches a log line.
#[derive(Clone, PartialEq, Eq)]
pub struct PasswordHash(pub String);

impl std::fmt::Debug for PasswordHash {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PasswordHash(<redacted>)")
    }
}

/// What cloud-init needs to know; every field comes from the spec or the
/// subnet/VPC rows, so it is fixed for the life of the VM.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct CloudInitInput {
    /// The login user (KEY-01).
    pub login_user: String,
    /// The public keys placed in the VM (`vm_ssh_keys`), in stored order.
    pub ssh_keys: Vec<String>,
    /// The hash of the login password, if one was set at creation (KEY-04);
    /// sent as `cipassword`, which Proxmox accepts pre-hashed.
    pub password_hash: Option<PasswordHash>,
    /// The guest hostname: the resource name.
    pub hostname: String,
    /// The nameserver: the VPC gateway (`.2`, NET-11).
    pub nameserver: Option<Ipv4Addr>,
    /// The search domain: `<vpc-name>.internal`.
    pub search_domain: Option<String>,
    /// Install pending security updates on first boot (IMG-13).
    pub package_upgrade: bool,
    /// A serial console (VM-07).
    pub serial_console: bool,
    /// Attach the static, install-only Tailscale vendor data.
    pub install_tailscale: bool,
}

/// Percent-encodes `text` the way Proxmox's `urlencoded` format expects
/// (only unreserved characters stay as they are).
fn url_encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for b in text.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The config keys cloud-init sets, plus the keys to remove.
///
/// Pure: the same input gives the same output, and the output is stable text
/// (a retry sees an empty diff, which is what makes the step idempotent).
pub fn cloud_init(input: &CloudInitInput) -> (BTreeMap<String, String>, Vec<String>) {
    let mut set = BTreeMap::new();
    let mut delete = Vec::new();
    set.insert("ciuser".into(), input.login_user.clone());
    if !input.ssh_keys.is_empty() {
        // Proxmox wants one key per line, URL-encoded (`format: urlencoded`).
        // One line per key; a key holding a control character is dropped.
        let lines: Vec<&str> = input
            .ssh_keys
            .iter()
            .map(String::as_str)
            .filter(|k| !k.chars().any(char::is_control))
            .collect();
        set.insert("sshkeys".into(), url_encode(&lines.join("\n")));
    }
    match &input.password_hash {
        Some(hash) => {
            set.insert("cipassword".into(), hash.0.clone());
        }
        None => delete.push("cipassword".into()),
    }
    // The gateway reserves this MAC's address (AD-06); the guest must ask for
    // DHCP. Proxmox's ipconfigN wants `ip=dhcp`, not a bare `dhcp` (#1039).
    set.insert("ipconfig0".into(), "ip=dhcp".into());
    if let Some(ns) = input.nameserver {
        set.insert("nameserver".into(), ns.to_string());
    }
    // No `hostname` key: Proxmox's QEMU cloud-init schema rejects it (#1039);
    // the guest keeps the image's hostname (user-data generation is a follow-up).
    if let Some(domain) = &input.search_domain {
        set.insert("searchdomain".into(), domain.clone());
    }
    set.insert(
        "ciupgrade".into(),
        if input.package_upgrade { "1" } else { "0" }.into(),
    );
    if input.serial_console {
        set.insert("serial0".into(), "socket".into());
    } else {
        delete.push("serial0".into());
    }
    if input.install_tailscale {
        set.insert("cicustom".into(), format!("vendor={TAILSCALE_VOLUME}"));
    }
    (set, delete)
}

/// The [`VmConfigUpdate`] a `set_vm_config` call carries.
pub fn cloud_init_update(input: &CloudInitInput) -> VmConfigUpdate {
    config_update(cloud_init(input))
}

fn config_update((set, delete): (BTreeMap<String, String>, Vec<String>)) -> VmConfigUpdate {
    let mut update = VmConfigUpdate::new();
    for (key, value) in set {
        update = update.set(&key, value);
    }
    for key in delete {
        update = update.delete(&key);
    }
    update
}

/// Whether the update would be empty when applied to the observed config.
pub fn cloud_init_applied(input: &CloudInitInput, vm: &Vm) -> bool {
    matches_config(&cloud_init(input), vm)
}

/// Apply custom vendor data while retaining Proxmox-generated user data.
pub(crate) fn cloud_init_with_vendor(
    input: &CloudInitInput,
    vm: &Vm,
    volume: &str,
) -> Option<VmConfigUpdate> {
    let (mut set, delete) = cloud_init(input);
    set.insert("cicustom".into(), format!("vendor={volume}"));
    let config = (set, delete);
    (!matches_config(&config, vm)).then(|| config_update(config))
}

fn matches_config((set, delete): &(BTreeMap<String, String>, Vec<String>), vm: &Vm) -> bool {
    // Proxmox masks the configured password.
    set.iter()
        .filter(|(key, _)| key.as_str() != "cipassword")
        .all(|(key, value)| vm.config_str(key).as_ref() == Some(value))
        && delete.iter().all(|key| !vm.config.contains_key(key))
}

/// The cloud-init update for a VM restored from a snapshot.
pub(crate) fn restore_cloud_init_update(input: &CloudInitInput, vm: &Vm) -> Option<VmConfigUpdate> {
    let (mut set, mut delete) = cloud_init(input);
    set.insert("ipconfig0".into(), "ip=dhcp".into());
    if input.ssh_keys.is_empty() {
        delete.push("sshkeys".into());
    }
    delete.retain(|key| vm.config.contains_key(key));
    let config = (set, delete);
    (!matches_config(&config, vm)).then(|| config_update(config))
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
            password_hash: None,
            hostname: "web-1".into(),
            nameserver: Some(Ipv4Addr::new(172, 16, 5, 2)),
            search_domain: Some("vpc-1.internal".into()),
            package_upgrade: true,
            serial_console: true,
            install_tailscale: false,
        }
    }

    #[test]
    fn generates_the_documented_keys() {
        let (set, delete) = cloud_init(&input());
        assert_eq!(set.get("ciuser").unwrap(), "ubuntu");
        assert_eq!(
            set.get("sshkeys").unwrap().as_str(),
            "ssh-ed25519%20AAAA%20test%40nephos%0Assh-rsa%20BBBB%20other%40nephos"
        );
        assert_eq!(set.get("ipconfig0").unwrap(), "ip=dhcp");
        assert_eq!(set.get("nameserver").unwrap(), "172.16.5.2");
        assert_eq!(set.get("searchdomain").unwrap(), "vpc-1.internal");
        assert_eq!(set.get("ciupgrade").unwrap(), "1");
        assert_eq!(set.get("serial0").unwrap(), "socket");
        assert_eq!(delete, vec!["cipassword".to_owned()]);
    }

    #[test]
    fn emitted_keys_are_exactly_the_proxmox_schema_set() {
        // Golden: pin the emitted key set so a stray `hostname` cannot slip back (#1039).
        let (set, _) = cloud_init(&input());
        let keys: Vec<&str> = set.keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            vec![
                "ciupgrade",
                "ciuser",
                "ipconfig0",
                "nameserver",
                "searchdomain",
                "serial0",
                "sshkeys",
            ]
        );
    }

    #[test]
    fn password_hash_is_sent_as_cipassword_and_never_debug_printed() {
        let mut i = input();
        i.password_hash = Some(PasswordHash("$6$salt$hashvalue".into()));
        let (set, delete) = cloud_init(&i);
        assert_eq!(set.get("cipassword").unwrap(), "$6$salt$hashvalue");
        assert!(!delete.contains(&"cipassword".to_owned()));
        assert!(!format!("{i:?}").contains("hashvalue"));
        // Proxmox hides cipassword on read; it must not block "applied".
        let (set, _) = cloud_init(&i);
        let mut vm = vm_with(&[]);
        for (k, v) in &set {
            if k != "cipassword" {
                vm.config
                    .insert(k.clone(), serde_json::Value::String(v.clone()));
            }
        }
        vm.config.insert(
            "cipassword".into(),
            serde_json::Value::String("**********".into()),
        );
        assert!(cloud_init_applied(&i, &vm));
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
        assert_eq!(delete, vec!["cipassword".to_owned(), "serial0".to_owned()]);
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
        assert!(del2.contains(&"serial0".to_owned()));
        assert!(
            !cloud_init_applied(&i2, &all),
            "serial0 still set: not applied"
        );
        let mut no_serial = all.clone();
        no_serial.config.remove("serial0");
        assert!(cloud_init_applied(&i2, &no_serial));
    }

    #[test]
    fn tailscale_is_opt_in_and_vendor_data_only_installs() {
        let mut input = input();
        assert!(!cloud_init(&input).0.contains_key("cicustom"));
        input.install_tailscale = true;
        assert_eq!(
            cloud_init(&input).0["cicustom"],
            format!("vendor={TAILSCALE_VOLUME}")
        );
        let data = include_str!("tailscale-vendor.yaml");
        assert!(data.contains("https://tailscale.com/install.sh"));
        for forbidden in ["tailscale up", "--auth", "tskey-", "tailscale set"] {
            assert!(!data.contains(forbidden));
        }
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
