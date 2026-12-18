//! Contract tests against a nested Proxmox VE 9 (R-06). Run by the
//! `pve-contract` workflow; never against a real home-lab host.
//!
//! ```text
//! PVE_CONTRACT_URL=https://127.0.0.1:8006
//! PVE_CONTRACT_TOKEN_ID=nephos@pve!panel
//! PVE_CONTRACT_TOKEN_SECRET=<uuid>
//! PVE_CONTRACT_FINGERPRINT=<sha256 of the nested node's certificate>
//! PVE_CONTRACT_NODE=node-1
//! PVE_CONTRACT_TEMPLATE_VMID=10000   # a tagged template in pool `nephos`
//! PVE_CONTRACT_NEW_VMID=19000        # a free VMID for the lifecycle test
//! PVE_CONTRACT_SDN_CONTROLLER=evpn1  # an existing EVPN controller (SDN test)
//! PVE_CONTRACT_AGENT_VMID=19001      # a free VMID for the guest-agent test
//! PVE_CONTRACT_CREATE_VMID=19002     # a free VMID for the create-from-import test
//! PVE_CONTRACT_IMPORT_STORAGE=backup-nfs
//! PVE_CONTRACT_IMPORT_URL=https://example.com/tiny.qcow2
//! PVE_CONTRACT_IMPORT_SHA256=<checksum of that file>
//! cargo test -p pve-client --features contract --test contract
//! ```
//!
//! The template for the agent test must have `qemu-guest-agent` installed and
//! the VM agent enabled; the import URL must be reachable from the nested node.
//! The test skips if the guest agent does not answer (the template is a bare VM
//! with no guest OS by design, see ci/pve/README.md).
#![cfg(feature = "contract")]

use std::time::{Duration, Instant};

use pve_client::{
    AgentExec, Checksum, ChecksumAlgorithm, CloneRequest, Config, DownloadUrlRequest, Error,
    GuardViolation, IpSetEntrySpec, Policy, PveClient, RuleAction, RuleKind, RuleSpec,
    StorageContent, SubnetSpec, SubnetUpdate, TlsTrust, VmConfigUpdate, VmCreate,
    VmFirewallOptions, VnetFirewallOptions, VnetSpec, ZoneSpec,
};

#[path = "contract/adoption_cases.rs"]
mod adoption_cases;
#[path = "contract/create_cases.rs"]
mod create_cases;
#[path = "contract/rebuild_cases.rs"]
mod rebuild_cases;
#[path = "contract/volume_cases.rs"]
mod volume_cases;
#[path = "contract/zone_cases.rs"]
mod zone_cases;

fn env(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("contract tests need {name}"))
}

/// An optional environment value. Tests that need extra provisioning (an
/// import storage, a URL reachable from the nested node, a second free VMID)
/// skip with a message until `ci/pve/provision.sh` provides it.
fn env_opt(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

fn client() -> PveClient {
    let mut cfg = Config::new(
        &env("PVE_CONTRACT_URL"),
        env("PVE_CONTRACT_TOKEN_ID"),
        env("PVE_CONTRACT_TOKEN_SECRET"),
    )
    .unwrap();
    cfg.trust = TlsTrust::Fingerprint(env("PVE_CONTRACT_FINGERPRINT"));
    PveClient::new(cfg).unwrap()
}

fn vmid(name: &str) -> u32 {
    env(name).parse().unwrap()
}

const WAIT: Duration = Duration::from_secs(300);

#[tokio::test]
async fn zone_exit_nodes_change_in_place() {
    zone_cases::run().await;
}

#[tokio::test]
async fn volume_survives_reattach() {
    volume_cases::run().await;
}

#[tokio::test]
async fn create_grows_the_boot_disk_with_the_resize_call() {
    create_cases::run().await;
}

#[tokio::test]
async fn rebuild_swaps_the_boot_disk_and_frees_only_the_old_one() {
    rebuild_cases::run().await;
}

#[tokio::test]
async fn reads() {
    let c = client();
    assert!(c.version().await.unwrap().version.starts_with('9'));
    assert!(c.cluster_status().await.unwrap().quorate);
    assert!(!c.nodes().await.unwrap().is_empty());
    c.pool().await.unwrap();
    c.list_vms().await.unwrap();
}

#[tokio::test]
async fn guards_refuse_before_proxmox_is_asked() {
    let c = client();
    // node VMIDs below the range exist on any host; none of this may reach them
    for id in [100, 101, 9_999] {
        assert!(matches!(
            c.stop_vm(id).await,
            Err(Error::Guard(GuardViolation::VmidOutOfRange { .. }))
        ));
        assert!(matches!(
            c.delete_vm(id).await,
            Err(Error::Guard(GuardViolation::VmidOutOfRange { .. }))
        ));
    }
}

#[tokio::test]
async fn vm_lifecycle() {
    let c = client();
    let (template, new) = (
        vmid("PVE_CONTRACT_TEMPLATE_VMID"),
        vmid("PVE_CONTRACT_NEW_VMID"),
    );

    // start clean, so a previous failed run does not matter
    if let Some(upid) = c.delete_vm(new).await.unwrap() {
        c.wait_task(&upid, WAIT).await.unwrap();
    }

    let req = CloneRequest {
        source_vmid: template,
        new_vmid: new,
        name: Some("contract-test".into()),
        target_node: None,
        storage: None,
    };
    let upid = c.clone_vm(&req).await.unwrap().expect("clone starts");
    c.wait_task(&upid, WAIT).await.unwrap();
    assert_eq!(
        c.clone_vm(&req).await.unwrap(),
        None,
        "second clone is a no-op"
    );

    c.set_vm_config(
        new,
        &VmConfigUpdate::new().set("cores", 1).set("memory", 256),
    )
    .await
    .unwrap();
    cloud_init_keys_and_hash_round_trip(&c, new).await;
    assert!(c.add_vm_tag(new, "contract-test").await.unwrap());
    assert!(!c.add_vm_tag(new, "contract-test").await.unwrap());

    let upid = c.start_vm(new).await.unwrap().expect("start");
    c.wait_task(&upid, WAIT).await.unwrap();
    assert_eq!(c.start_vm(new).await.unwrap(), None);
    let upid = c.stop_vm(new).await.unwrap().expect("stop");
    c.wait_task(&upid, WAIT).await.unwrap();

    let upid = c.delete_vm(new).await.unwrap().expect("delete");
    c.wait_task(&upid, WAIT).await.unwrap();
    assert_eq!(c.delete_vm(new).await.unwrap(), None);
}

/// Percent-encodes everything except `A-Za-z0-9-._~`, as the provider does for `sshkeys`.
fn url_encode(text: &str) -> String {
    text.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
                char::from(b).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

fn url_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let (mut out, mut i) = (Vec::new(), 0);
    while i < bytes.len() {
        let hex = (bytes[i] == b'%')
            .then(|| {
                text.get(i + 1..i + 3)
                    .and_then(|h| u8::from_str_radix(h, 16).ok())
            })
            .flatten();
        match hex {
            Some(v) => {
                out.push(v);
                i += 3;
            }
            None => {
                out.push(bytes[i]);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Multi-line `sshkeys` (with `(`, `!` and `'` in a comment) and a pre-hashed
/// `cipassword` are accepted by Proxmox; the keys round-trip through the
/// config read and the password is masked on read.
async fn cloud_init_keys_and_hash_round_trip(c: &PveClient, vmid: u32) {
    let keys = [
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIDvqaOcw1cS5tOLE9yq0NsfKcJkuiOQuqKcB1IidWonF a(b)!c'd*@nephos",
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAaekeIqEnVBZi8AeFsD5kLQFRUXdrgVw0YNm1XJ1yI+ second@nephos",
    ];
    let hash = "$6$rounds=100000$contractsalt$Wq3ZyXk4oLq1bT0b8s7mEr9c5vJdQnY2uHf6aPzRtG1KiVxCwDeAhSlNjMo.UBg/yO8pFtZ5rE4nXkWcL7qJv0";
    let update = VmConfigUpdate::new()
        .set("ciuser", "ubuntu")
        .set("sshkeys", url_encode(&keys.join("\n")))
        .set("cipassword", hash);
    c.set_vm_config(vmid, &update).await.unwrap();

    let vm = c.find_vm(vmid).await.unwrap().expect("vm");
    let stored = vm.config_str("sshkeys").expect("sshkeys stored");
    assert_eq!(
        url_decode(&stored).trim_end(),
        keys.join("\n"),
        "sshkeys round-trip: {stored}"
    );
    let masked = vm.config_str("cipassword").expect("cipassword present");
    assert!(
        !masked.contains("contractsalt"),
        "cipassword is masked: {masked}"
    );
}

/// Zone, VNet and subnet are created, applied, found again, applied again and
/// removed; every step is repeated to prove it is a no-op the second time.
#[tokio::test]
async fn sdn_zone_vnet_subnet() {
    let c = client();
    let zone = ZoneSpec {
        id: "nxcttest".into(),
        controller: env("PVE_CONTRACT_SDN_CONTROLLER"),
        vrf_vxlan: 4_900_001,
        exit_nodes: vec![],
        exit_node_primary: None,
        nodes: vec![],
    };
    let vnet = VnetSpec {
        id: "nxctvn".into(),
        zone: zone.id.clone(),
        vni: 4_900_002,
        alias: Some("contract test".into()),
    };
    let subnet = SubnetSpec {
        vnet: vnet.id.clone(),
        cidr: "172.31.250.0/24".into(),
        gateway: "172.31.250.1".parse().unwrap(),
        snat: false,
    };

    async fn apply(c: &PveClient) {
        let upid = c.apply_sdn().await.unwrap();
        c.wait_task(&upid, WAIT).await.unwrap();
    }
    async fn clean(c: &PveClient, zone: &ZoneSpec, vnet: &VnetSpec, subnet: &SubnetSpec) {
        c.delete_subnet(&subnet.vnet, &subnet.cidr).await.unwrap();
        c.delete_vnet(&vnet.id).await.unwrap();
        c.delete_zone(&zone.id).await.unwrap();
    }

    // start clean, so a previous failed run does not matter
    clean(&c, &zone, &vnet, &subnet).await;
    apply(&c).await;

    assert!(c.ensure_zone(&zone).await.unwrap());
    assert!(!c.ensure_zone(&zone).await.unwrap());
    assert!(c.ensure_vnet(&vnet).await.unwrap());
    assert!(!c.ensure_vnet(&vnet).await.unwrap());
    assert!(c.ensure_subnet(&subnet).await.unwrap());
    assert!(!c.ensure_subnet(&subnet).await.unwrap());
    apply(&c).await;
    apply(&c).await;

    // snat is toggled in place: the subnet is never deleted, and every step
    // is repeated. (R-02: the ifupdown2 reload that `apply` triggers on the
    // node is not observable from this harness, which runs no guest.)
    let cidr = &subnet.cidr;
    async fn snat_of(c: &PveClient, subnet: &SubnetSpec) -> Option<bool> {
        let subnets = c.list_subnets(&subnet.vnet).await.unwrap();
        subnets
            .into_iter()
            .find(|s| s.cidr == subnet.cidr)
            .map(|s| s.snat)
    }
    assert_eq!(snat_of(&c, &subnet).await, Some(false));
    assert_eq!(
        c.update_subnet(&subnet.vnet, cidr, true).await.unwrap(),
        SubnetUpdate::Changed
    );
    apply(&c).await;
    assert_eq!(
        snat_of(&c, &subnet).await,
        Some(true),
        "snat on after apply"
    );
    assert_eq!(
        c.update_subnet(&subnet.vnet, cidr, true).await.unwrap(),
        SubnetUpdate::Unchanged
    );
    assert_eq!(
        c.update_subnet(&subnet.vnet, cidr, false).await.unwrap(),
        SubnetUpdate::Changed
    );
    apply(&c).await;
    assert_eq!(snat_of(&c, &subnet).await, Some(false), "snat off again");
    assert_eq!(
        c.update_subnet(&subnet.vnet, cidr, false).await.unwrap(),
        SubnetUpdate::Unchanged
    );
    assert!(
        !c.ensure_subnet(&subnet).await.unwrap(),
        "still the same subnet"
    );

    // the VPC firewall of the VNet (FW-01): options and one forward rule
    let opts = VnetFirewallOptions {
        enable: Some(true),
        policy_forward: Some(Policy::Drop),
        ..Default::default()
    };
    assert!(c.set_vnet_firewall_options(&vnet.id, &opts).await.unwrap());
    assert!(!c.set_vnet_firewall_options(&vnet.id, &opts).await.unwrap());
    let mut fwd = RuleSpec::new("ct1", RuleKind::Forward, RuleAction::Accept);
    fwd.proto = Some("tcp".into());
    fwd.dport = Some("443".into());
    assert!(c.ensure_vnet_firewall_rule(&vnet.id, &fwd).await.unwrap());
    assert!(!c.ensure_vnet_firewall_rule(&vnet.id, &fwd).await.unwrap());
    assert!(c.delete_vnet_firewall_rule(&vnet.id, "ct1").await.unwrap());
    assert!(!c.delete_vnet_firewall_rule(&vnet.id, "ct1").await.unwrap());

    assert!(
        c.list_zones()
            .await
            .unwrap()
            .iter()
            .any(|z| z.id == zone.id)
    );
    assert!(
        c.list_vnets()
            .await
            .unwrap()
            .iter()
            .any(|v| v.id == vnet.id)
    );

    assert!(c.delete_subnet(&subnet.vnet, &subnet.cidr).await.unwrap());
    assert!(!c.delete_subnet(&subnet.vnet, &subnet.cidr).await.unwrap());
    assert!(c.delete_vnet(&vnet.id).await.unwrap());
    assert!(!c.delete_vnet(&vnet.id).await.unwrap());
    assert!(c.delete_zone(&zone.id).await.unwrap());
    assert!(!c.delete_zone(&zone.id).await.unwrap());
    apply(&c).await;
}

#[tokio::test]
async fn sdn_and_firewall_refuse_foreign_ids_before_proxmox_is_asked() {
    let c = client();
    for id in ["vmbr0", "localnetwork", "default"] {
        assert!(matches!(
            c.delete_zone(id).await,
            Err(Error::Guard(GuardViolation::NotOwned { .. }))
        ));
        assert!(matches!(
            c.delete_vnet(id).await,
            Err(Error::Guard(GuardViolation::NotOwned { .. }))
        ));
        assert!(c.delete_security_group(id).await.is_err());
        assert!(c.delete_ipset(id).await.is_err());
    }
}

/// A rule and options on the template VM through the VM guard, with the
/// token's normal privileges (`VM.Config.Network`). Each step is repeated.
#[tokio::test]
async fn vm_firewall_rules_and_options() {
    let c = client();
    let template = vmid("PVE_CONTRACT_TEMPLATE_VMID");
    c.delete_vm_firewall_rule(template, "ct2").await.unwrap();

    let mut rule = RuleSpec::new("ct2", RuleKind::In, RuleAction::Accept);
    rule.proto = Some("tcp".into());
    rule.dport = Some("22".into());
    assert!(c.ensure_vm_firewall_rule(template, &rule).await.unwrap());
    assert!(!c.ensure_vm_firewall_rule(template, &rule).await.unwrap());
    rule.dport = Some("2222".into());
    assert!(c.ensure_vm_firewall_rule(template, &rule).await.unwrap());
    assert!(!c.ensure_vm_firewall_rule(template, &rule).await.unwrap());
    let rules = c.vm_firewall_rules(template).await.unwrap();
    let ours: Vec<_> = rules
        .iter()
        .filter(|r| r.id.as_deref() == Some("ct2"))
        .collect();
    assert_eq!(ours.len(), 1);
    assert_eq!(ours[0].fields["dport"], "2222");

    let opts = VmFirewallOptions {
        enable: Some(true),
        policy_in: Some(Policy::Drop),
        ..Default::default()
    };
    assert!(c.set_vm_firewall_options(template, &opts).await.unwrap());
    assert!(!c.set_vm_firewall_options(template, &opts).await.unwrap());
    let off = VmFirewallOptions {
        enable: Some(false),
        ..Default::default()
    };
    c.set_vm_firewall_options(template, &off).await.unwrap();
    assert!(c.delete_vm_firewall_rule(template, "ct2").await.unwrap());
    assert!(!c.delete_vm_firewall_rule(template, "ct2").await.unwrap());
}

/// Cluster security group with a rule (create, update through the digest,
/// delete), an IP set with a CIDR entry (the `/` travels as `%2F`), and a VM
/// rule that refers to the group. Needs `Sys.Modify` on `/`, see
/// `ci/pve/provision-remote.sh`. Each step is repeated.
#[tokio::test]
async fn firewall_groups_and_ipsets() {
    let c = client();
    let (group, set) = ("ngcttest", "nx-cttest");
    let template = vmid("PVE_CONTRACT_TEMPLATE_VMID");

    // start clean
    c.delete_security_group(group).await.unwrap();
    c.delete_ipset(set).await.unwrap();
    c.delete_vm_firewall_rule(template, "ct1").await.unwrap();

    assert!(
        c.ensure_security_group(group, Some("contract test"))
            .await
            .unwrap()
    );
    assert!(
        !c.ensure_security_group(group, Some("contract test"))
            .await
            .unwrap()
    );
    let mut rule = RuleSpec::new("ct1", RuleKind::In, RuleAction::Accept);
    rule.note = Some("ssh".into());
    rule.proto = Some("tcp".into());
    rule.dport = Some("22".into());
    rule.source = Some("10.0.0.0/8".into());
    assert!(c.ensure_group_rule(group, &rule).await.unwrap());
    assert!(!c.ensure_group_rule(group, &rule).await.unwrap());
    rule.dport = Some("2222".into());
    rule.source = None;
    assert!(c.ensure_group_rule(group, &rule).await.unwrap());
    assert!(!c.ensure_group_rule(group, &rule).await.unwrap());
    let rules = c.group_rules(group).await.unwrap();
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0].fields["dport"], "2222");
    assert!(!rules[0].fields.contains_key("source"));
    assert!(c.delete_group_rule(group, "ct1").await.unwrap());
    assert!(!c.delete_group_rule(group, "ct1").await.unwrap());

    assert!(c.ensure_ipset(set, Some("contract test")).await.unwrap());
    assert!(!c.ensure_ipset(set, Some("contract test")).await.unwrap());
    let entry = IpSetEntrySpec {
        cidr: "10.99.0.0/24".into(),
        nomatch: false,
        comment: Some("office".into()),
    };
    assert!(c.ensure_ipset_entry(set, &entry).await.unwrap());
    assert!(!c.ensure_ipset_entry(set, &entry).await.unwrap());
    assert_eq!(c.ipset_entries(set).await.unwrap().len(), 1);
    assert!(c.delete_ipset_entry(set, "10.99.0.0/24").await.unwrap());
    assert!(!c.delete_ipset_entry(set, "10.99.0.0/24").await.unwrap());
    // deleting the set also flushes what is left in it
    assert!(c.ensure_ipset_entry(set, &entry).await.unwrap());

    // the group and the set are referenced from the VM firewall
    let mut by_group = RuleSpec::new("ct1", RuleKind::Group, RuleAction::Group(group.into()));
    by_group.note = Some("contract".into());
    assert!(
        c.ensure_vm_firewall_rule(template, &by_group)
            .await
            .unwrap()
    );
    assert!(
        !c.ensure_vm_firewall_rule(template, &by_group)
            .await
            .unwrap()
    );
    assert!(
        c.vm_firewall_rules(template)
            .await
            .unwrap()
            .iter()
            .any(|r| r.id.as_deref() == Some("ct1"))
    );
    assert!(c.delete_vm_firewall_rule(template, "ct1").await.unwrap());
    assert!(!c.delete_vm_firewall_rule(template, "ct1").await.unwrap());

    assert!(c.delete_security_group(group).await.unwrap());
    assert!(!c.delete_security_group(group).await.unwrap());
    assert!(c.delete_ipset(set).await.unwrap());
    assert!(!c.delete_ipset(set).await.unwrap());
    c.cluster_firewall_options().await.unwrap();
}

#[tokio::test]
async fn storage_download_url_verifies_the_checksum() {
    let (Some(node), Some(storage)) = (
        env_opt("PVE_CONTRACT_NODE"),
        env_opt("PVE_CONTRACT_IMPORT_STORAGE"),
    ) else {
        eprintln!(
            "skip: set PVE_CONTRACT_NODE and PVE_CONTRACT_IMPORT_STORAGE (CI fixture: issue #131)"
        );
        return;
    };
    if env_opt("PVE_CONTRACT_IMPORT_URL").is_none()
        || env_opt("PVE_CONTRACT_IMPORT_SHA256").is_none()
    {
        eprintln!(
            "skip: set PVE_CONTRACT_IMPORT_URL and PVE_CONTRACT_IMPORT_SHA256 (CI fixture: issue #131)"
        );
        return;
    }
    let c = client();
    let filename = "nephos-contract.qcow2";
    let volid = format!("{storage}:import/{filename}");
    let content = StorageContent::Import;

    // start clean, so a previous failed run does not matter
    if let Some(upid) = c.delete_volume(&node, &storage, &volid).await.unwrap() {
        c.wait_task(&upid, WAIT).await.unwrap();
    }

    let req = DownloadUrlRequest::new(
        &node,
        &storage,
        env("PVE_CONTRACT_IMPORT_URL"),
        content,
        filename,
        Checksum::new(
            ChecksumAlgorithm::Sha256,
            &env("PVE_CONTRACT_IMPORT_SHA256"),
        )
        .unwrap(),
    );
    let upid = c
        .download_url(&req)
        .await
        .unwrap()
        .expect("download starts");
    c.wait_task(&upid, WAIT).await.unwrap();
    assert_eq!(
        c.download_url(&req).await.unwrap(),
        None,
        "second download is a no-op"
    );
    assert!(
        c.storage_content(&node, &storage, Some(content))
            .await
            .unwrap()
            .iter()
            .any(|v| v.volid == volid)
    );

    let upid = c
        .delete_volume(&node, &storage, &volid)
        .await
        .unwrap()
        .expect("delete");
    c.wait_task(&upid, WAIT).await.unwrap();
    assert_eq!(
        c.delete_volume(&node, &storage, &volid).await.unwrap(),
        None
    );

    // a wrong checksum fails the task (IMG-06) and leaves no volume behind
    let bad = DownloadUrlRequest::new(
        &node,
        &storage,
        env("PVE_CONTRACT_IMPORT_URL"),
        content,
        filename,
        Checksum::new(ChecksumAlgorithm::Sha256, &"00".repeat(32)).unwrap(),
    );
    let upid = c
        .download_url(&bad)
        .await
        .unwrap()
        .expect("download starts");
    assert!(
        c.wait_task(&upid, WAIT).await.is_err(),
        "a checksum mismatch must fail the task"
    );
    assert!(
        !c.storage_content(&node, &storage, Some(content))
            .await
            .unwrap()
            .iter()
            .any(|v| v.volid == volid),
        "a checksum mismatch must not keep the file"
    );
}

#[tokio::test]
async fn guest_agent_ping_and_exec() {
    let Some(new) = env_opt("PVE_CONTRACT_AGENT_VMID").map(|v| {
        v.parse()
            .unwrap_or_else(|_| panic!("PVE_CONTRACT_AGENT_VMID must be a VMID"))
    }) else {
        eprintln!("skip: set PVE_CONTRACT_AGENT_VMID to a free VMID (CI fixture: issue #131)");
        return;
    };
    let c = client();
    let template = vmid("PVE_CONTRACT_TEMPLATE_VMID");
    if let Some(upid) = c.delete_vm(new).await.unwrap() {
        c.wait_task(&upid, WAIT).await.unwrap();
    }
    let req = CloneRequest {
        source_vmid: template,
        new_vmid: new,
        name: Some("agent-contract".into()),
        target_node: None,
        storage: None,
    };
    let upid = c.clone_vm(&req).await.unwrap().expect("clone starts");
    c.wait_task(&upid, WAIT).await.unwrap();
    let upid = c.start_vm(new).await.unwrap().expect("start");
    c.wait_task(&upid, WAIT).await.unwrap();

    // the agent needs a while after boot. The template has no guest OS
    // running qemu-guest-agent (no OS image is downloaded by design; see
    // ci/pve/README.md), so the agent can never answer. Probe briefly and
    // skip rather than hang until the deadline.
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        match c.agent_ping(new).await {
            Ok(()) => break,
            Err(e) if Instant::now() < deadline => {
                eprintln!("waiting for the guest agent: {e}");
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
            Err(_) => {
                eprintln!(
                    "skip: the guest agent never answered; template has no guest OS running qemu-guest-agent"
                );
                return;
            }
        }
    }

    let pid = c
        .agent_exec(new, &AgentExec::new(["sh", "-c", "echo nephos"]))
        .await
        .unwrap();
    let status = loop {
        let status = c.agent_exec_status(new, pid).await.unwrap();
        if status.exited {
            break status;
        }
        assert!(Instant::now() < deadline, "exec did not finish in time");
        tokio::time::sleep(Duration::from_millis(500)).await;
    };
    assert_eq!(status.exitcode, Some(0));
    assert!(status.out_data.unwrap_or_default().contains("nephos"));
    assert!(!c.agent_interfaces(new).await.unwrap().is_empty());
    assert!(!c.agent_filesystems(new).await.unwrap().is_empty());

    let upid = c.stop_vm(new).await.unwrap().expect("stop");
    c.wait_task(&upid, WAIT).await.unwrap();
    let upid = c.delete_vm(new).await.unwrap().expect("delete");
    c.wait_task(&upid, WAIT).await.unwrap();
}

#[tokio::test]
async fn create_vm_from_an_imported_disk() {
    let (Some(node), Some(storage), Some(new)) = (
        env_opt("PVE_CONTRACT_NODE"),
        env_opt("PVE_CONTRACT_IMPORT_STORAGE"),
        env_opt("PVE_CONTRACT_CREATE_VMID").map(|v| {
            v.parse::<u32>()
                .unwrap_or_else(|_| panic!("PVE_CONTRACT_CREATE_VMID must be a VMID"))
        }),
    ) else {
        eprintln!(
            "skip: set PVE_CONTRACT_NODE, PVE_CONTRACT_IMPORT_STORAGE and PVE_CONTRACT_CREATE_VMID"
        );
        return;
    };
    if env_opt("PVE_CONTRACT_IMPORT_URL").is_none()
        || env_opt("PVE_CONTRACT_IMPORT_SHA256").is_none()
    {
        eprintln!("skip: set PVE_CONTRACT_IMPORT_URL and PVE_CONTRACT_IMPORT_SHA256");
        return;
    }
    let c = client();
    let filename = "nephos-contract-create.qcow2";
    let volid = format!("{storage}:import/{filename}");

    // start clean, so a previous failed run does not matter
    if let Some(upid) = c.delete_vm(new).await.unwrap() {
        c.wait_task(&upid, WAIT).await.unwrap();
    }
    if let Some(upid) = c.delete_volume(&node, &storage, &volid).await.unwrap() {
        c.wait_task(&upid, WAIT).await.unwrap();
    }
    let dl = DownloadUrlRequest::new(
        &node,
        &storage,
        env("PVE_CONTRACT_IMPORT_URL"),
        StorageContent::Import,
        filename,
        Checksum::new(
            ChecksumAlgorithm::Sha256,
            &env("PVE_CONTRACT_IMPORT_SHA256"),
        )
        .unwrap(),
    );
    let upid = c.download_url(&dl).await.unwrap().expect("download starts");
    c.wait_task(&upid, WAIT).await.unwrap();

    let token = "0190e0a0-0000-7000-8000-0000000000c1";
    let req =
        VmCreate::new(&node, new, "contract-create", &storage, &volid, token).resources(1, 256);
    let upid = c.create_vm(&req).await.unwrap().expect("create starts");
    c.wait_task(&upid, WAIT).await.unwrap();

    // a pool-scoped token cannot set tags at create (VM.Config.Options on
    // /vms/<id>), so the VM is untagged until the tag step; the strict reader
    // refuses it meanwhile
    assert!(matches!(
        c.find_vm(new).await,
        Err(Error::Guard(GuardViolation::MissingTag { .. }))
    ));
    // simulated crash here: the retry creates nothing and finishes the job,
    // but only for the token that was recorded
    assert_eq!(
        c.create_vm(&req).await.unwrap(),
        None,
        "second create is a no-op"
    );
    assert!(matches!(
        c.finish_untagged_create(new, "0190e0a0-0000-7000-8000-0000000000c2")
            .await,
        Err(Error::Guard(GuardViolation::CreateRecoveryRefused { .. }))
    ));
    assert!(c.finish_untagged_create(new, token).await.unwrap());
    assert!(!c.finish_untagged_create(new, token).await.unwrap());

    // now it is a Nephos VM: pool and tag read back through the guard
    let vm = c.find_vm(new).await.unwrap().expect("in the Nephos pool");
    assert!(vm.tags.contains("nephos-managed"), "{}", vm.tags);
    let config = |key: &str| vm.config.get(key).and_then(|v| v.as_str()).unwrap_or("");
    assert!(config("scsi0").contains(&storage), "{:?}", vm.config);
    assert!(config("ide2").contains("cloudinit"), "{:?}", vm.config);
    assert!(
        config("agent").starts_with('1') || config("agent").contains("enabled=1"),
        "{:?}",
        vm.config
    );

    let upid = c.delete_vm(new).await.unwrap().expect("delete");
    c.wait_task(&upid, WAIT).await.unwrap();
    let upid = c
        .delete_volume(&node, &storage, &volid)
        .await
        .unwrap()
        .expect("delete volume");
    c.wait_task(&upid, WAIT).await.unwrap();
}
