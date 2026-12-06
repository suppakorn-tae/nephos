//! Contract tests against a nested Proxmox VE 9 (R-06). Run by the
//! `pve-contract` workflow; never against a real home-lab host.
//!
//! ```text
//! PVE_CONTRACT_URL=https://127.0.0.1:8006
//! PVE_CONTRACT_TOKEN_ID=nephos@pve!panel
//! PVE_CONTRACT_TOKEN_SECRET=<uuid>
//! PVE_CONTRACT_FINGERPRINT=<sha256 of the nested node's certificate>
//! PVE_CONTRACT_TEMPLATE_VMID=10000   # a tagged template in pool `nephos`
//! PVE_CONTRACT_NEW_VMID=19000        # a free VMID for the lifecycle test
//! PVE_CONTRACT_SDN_CONTROLLER=evpn1  # an existing EVPN controller (SDN test)
//! cargo test -p pve-client --features contract --test contract
//! ```
#![cfg(feature = "contract")]

use std::time::Duration;

use pve_client::{
    CloneRequest, Config, Error, GuardViolation, IpSetEntrySpec, Policy, PveClient, RuleAction,
    RuleKind, RuleSpec, SubnetSpec, TlsTrust, VmConfigUpdate, VmFirewallOptions,
    VnetFirewallOptions, VnetSpec, ZoneSpec,
};

fn env(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("contract tests need {name}"))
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
