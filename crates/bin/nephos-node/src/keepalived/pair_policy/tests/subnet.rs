//! Exercises subnet egress and gateway exemptions in the isolated routing fixture.

use super::*;

fn subnet_egress_config() -> DesiredHostConfig {
    let mut config = config();
    config.nat_rules.push(
        serde_json::from_value(json!({
            "type":"egress_snat",
            "vpc_id":"01936f8a-0000-7000-8000-000000000003",
            "subnet_id":"01936f8a-0000-7000-8000-000000000004",
            "subnet":"172.16.4.0",
            "vrf_id":1001,
            "vrf_device":"vrf_labz",
            "source_address":"198.51.100.10",
            "egress_interface":"vmbr1.98"
        }))
        .unwrap(),
    );
    config.vrf_routes.push(
        serde_json::from_value(json!({
            "vpc_id":"01936f8a-0000-7000-8000-000000000003",
            "vrf_id":1001,
            "default_via":"198.51.100.1",
            "source_address":"198.51.100.11",
            "egress_interface":"vmbr1.98",
            "mtu":1450
        }))
        .unwrap(),
    );
    config.keepalived_instances.push(KeepalivedInstance {
        name: "subnet-egress".to_owned(),
        interface: "vmbr1.98".to_owned(),
        virtual_router_id: 98,
        priority: 150,
        virtual_addresses: vec!["198.51.100.10".parse().unwrap()],
    });
    config
}

const OWNER: &str = "subnet-egress";
const TAG: &str = "243";

fn hold_subnet_vip(lab: &Lab, held: bool) {
    let mut kernel = lab.host.0.lock().unwrap();
    kernel.addresses.retain(|link| link["ifname"] != "vmbr1.98");
    if held {
        kernel
            .addresses
            .push(json!({"ifname":"vmbr1.98","addr_info":[{"local":"198.51.100.10"}]}));
    }
}

fn local_gateways(lab: &Lab, addresses: &[&str]) {
    let mut kernel = lab.host.0.lock().unwrap();
    kernel
        .addresses
        .retain(|link| link["ifname"] != "example-gw");
    kernel.addresses.push(json!({
        "ifname":"example-gw",
        "addr_info": addresses.iter().map(|address| json!({ "local": address })).collect::<Vec<_>>()
    }));
}

fn second_subnet(config: &mut DesiredHostConfig) {
    let NatRule::EgressSnat(mut second) = config.nat_rules.last().unwrap().clone() else {
        unreachable!();
    };
    second.subnet = "172.16.5.0".parse().unwrap();
    second.subnet_id = "01936f8a-0000-7000-8000-000000000005".parse().unwrap();
    config.nat_rules.push(NatRule::EgressSnat(second));
}

fn managed_lookups(lab: &Lab) -> usize {
    lab.host
        .0
        .lock()
        .unwrap()
        .rules
        .iter()
        .filter(|row| row["priority"] == 900 && row["protocol"] == TAG)
        .count()
}

#[test]
fn running_master_migrates_legacy_table_98_before_backup() {
    let lab = Lab::new();
    let config = subnet_egress_config();
    hold_subnet_vip(&lab, true);
    local_gateways(&lab, &["172.16.4.7"]);
    let foreign_rule =
        json!({"priority":900,"src":"172.16.5.0","srclen":24,"table":"98","protocol":"0"});
    let foreign_route = json!({"type":"1","dst":"192.0.2.0/24","dev":"vmbr1.98","scope":"253",
        "table":"98","protocol":"3","flags":[]});
    {
        let mut kernel = lab.host.0.lock().unwrap();
        kernel.rules.extend([
            foreign_rule.clone(),
            json!({"priority":900,"src":"172.16.4.0","srclen":24,"table":"98","protocol":"0"}),
            json!({"priority":850,"src":"all","dst":"172.16.4.7","table":"1001","protocol":"0"}),
        ]);
        kernel.routes = vec![
            foreign_route.clone(),
            json!({"type":"1","dst":"172.16.4.0/24","dev":"vrf_labz","scope":"253",
                "table":"98","protocol":"3","flags":[]}),
            json!({"type":"1","dst":"198.51.100.0/24","dev":"vmbr1.98","scope":"253",
                "table":"98","protocol":"3","flags":[]}),
            json!({"type":"1","dst":"default","gateway":"198.51.100.1","dev":"vmbr1.98",
                "scope":"0","table":"98","protocol":"3","flags":[]}),
        ];
    }
    lab.apply(&config);
    // The pool pairs hold no VIP here: they install their return policy
    // (table 10401) first. The subnet migration still starts with the legacy
    // lookup withdrawal.
    let ops = lab.operations();
    let subnet_ops: Vec<_> = ops.iter().filter(|op| !op.contains("10401")).collect();
    assert_eq!(
        subnet_ops[0],
        "rule del pref 900 from 172.16.4.0/24 lookup 98 protocol 0"
    );
    assert_eq!(managed_lookups(&lab), 1);
    lab.apply(&config);
    assert!(lab.operations().is_empty());

    hold_subnet_vip(&lab, false);
    lab.event(OWNER, "BACKUP").unwrap();
    lab.event(OWNER, "BACKUP").unwrap();
    let kernel = lab.host.0.lock().unwrap();
    // Table 98 is back to the foreign route; the pool return table stays.
    let table_98: Vec<_> = kernel
        .routes
        .iter()
        .filter(|r| r["table"] == "98")
        .collect();
    assert_eq!(table_98, [&foreign_route]);
    assert!(kernel.rules.contains(&foreign_rule));
    assert!(
        !kernel
            .rules
            .iter()
            .any(|row| row["priority"] == 900 && row["src"] == "172.16.4.0")
    );
    assert!(
        kernel
            .rules
            .iter()
            .any(|row| row["priority"] == 850 && row["protocol"] == TAG)
    );
}

#[test]
fn ambiguous_legacy_delete_preserves_the_foreign_lookup_and_routes() {
    let config = subnet_egress_config();
    for (legacy, extra) in [
        (
            json!({"priority":900,"src":"172.16.4.0","srclen":24,"table":"98","protocol":"0"}),
            json!({"iif":"example-vlan"}),
        ),
        (
            json!({"priority":850,"src":"all","dst":"172.16.4.7","table":"1001","protocol":"0"}),
            json!({"src":"172.16.5.0","srclen":24}),
        ),
    ] {
        let lab = Lab::new();
        hold_subnet_vip(&lab, true);
        local_gateways(&lab, &["172.16.4.7"]);
        let mut foreign = legacy.clone();
        foreign["protocol"] = json!("4");
        foreign
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        lab.host
            .0
            .lock()
            .unwrap()
            .rules
            .extend([foreign.clone(), legacy.clone()]);
        let error = lab
            .plane()
            .apply(SECTION, &render(&config, SECTION).unwrap(), &config)
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("legacy routing rule overlaps a foreign rule")
        );
        let kernel = lab.host.0.lock().unwrap();
        assert!(kernel.rules.contains(&foreign) && kernel.rules.contains(&legacy));
        assert!(
            kernel
                .operations
                .iter()
                .all(|op| !op.starts_with("route del"))
        );
    }
}

#[test]
fn failed_route_dump_withdraws_only_the_subnet_lookup_that_lost_its_vip() {
    let lab = Lab::new();
    let mut config = subnet_egress_config();
    second_subnet(&mut config);
    let NatRule::EgressSnat(second) = config.nat_rules.last_mut().unwrap() else {
        unreachable!();
    };
    second.source_address = "198.51.100.20".parse().unwrap();
    let mut peer = config.keepalived_instances.last().unwrap().clone();
    peer.name = "other-egress".to_owned();
    peer.virtual_router_id += 1;
    peer.virtual_addresses = vec!["198.51.100.20".parse().unwrap()];
    config.keepalived_instances.push(peer);
    {
        let mut kernel = lab.host.0.lock().unwrap();
        kernel
            .addresses
            .push(json!({"ifname":"vmbr1.98","addr_info":[
                {"local":"198.51.100.10"}, {"local":"198.51.100.20"}
            ]}));
    }
    lab.apply(&config);
    assert_eq!(managed_lookups(&lab), 2);
    {
        let mut kernel = lab.host.0.lock().unwrap();
        kernel.addresses[0]["addr_info"]
            .as_array_mut()
            .unwrap()
            .remove(0);
        kernel.fail_route_inventory = true;
    }
    for _ in 0..2 {
        let error = lab.event(OWNER, "BACKUP").unwrap_err();
        assert!(error.to_string().contains("route inventory failed"));
    }
    let kernel = lab.host.0.lock().unwrap();
    let lookups: Vec<_> = kernel
        .rules
        .iter()
        .filter(|row| row["priority"] == 900 && row["protocol"] == TAG)
        .collect();
    assert_eq!(lookups.len(), 1);
    assert_eq!(lookups[0]["src"], "172.16.5.0");
    let dir = lab.dir.path().join("vrrp");
    assert_eq!(fs::read_to_string(dir.join(OWNER)).unwrap(), "BACKUP");
    assert_eq!(
        fs::read_to_string(dir.join("other-egress")).unwrap(),
        "MASTER"
    );
}

#[test]
fn first_apply_and_backup_preserve_foreign_table_98_routes_and_lookups() {
    let lab = Lab::new();
    let foreign_route = json!({"type":"1","dst":"192.0.2.0/24","scope":"253",
        "table":"98","protocol":"3","dev":"vmbr1.98"});
    let foreign_lookup =
        json!({"priority":900,"src":"172.16.4.0","srclen":24,"table":"98","protocol":"3"});
    {
        let mut kernel = lab.host.0.lock().unwrap();
        kernel.routes = vec![foreign_route.clone()];
        kernel.rules.push(foreign_lookup.clone());
    }
    lab.apply(&empty_config());
    assert!(lab.operations().is_empty());

    let config = subnet_egress_config();
    hold_subnet_vip(&lab, true);
    lab.apply(&config);
    assert_eq!(managed_lookups(&lab), 1);
    hold_subnet_vip(&lab, false);
    lab.event(OWNER, "BACKUP").unwrap();
    let kernel = lab.host.0.lock().unwrap();
    assert!(kernel.rules.contains(&foreign_lookup));
    // Table 98 is back to the foreign route; the pool return table stays.
    let table_98: Vec<_> = kernel
        .routes
        .iter()
        .filter(|r| r["table"] == "98")
        .collect();
    assert_eq!(table_98, [&foreign_route]);
}

#[test]
fn retired_subnet_lookups_use_verified_exact_identity() {
    let lab = Lab::new();
    let mut config = subnet_egress_config();
    second_subnet(&mut config);
    hold_subnet_vip(&lab, true);
    lab.apply(&config);

    let foreign =
        json!({"priority":900,"src":"172.16.5.0","srclen":24,"table":"98","protocol":"3"});
    lab.host.0.lock().unwrap().rules.insert(0, foreign.clone());
    config.nat_rules.pop();
    lab.operations();
    lab.host.0.lock().unwrap().ignore_subnet_delete_once = true;
    let error = lab
        .plane()
        .apply(SECTION, &render(&config, SECTION).unwrap(), &config)
        .unwrap_err();
    assert!(error.to_string().contains("routing entry still present"));
    assert_eq!(managed_lookups(&lab), 2);
    assert!(
        lab.operations()
            .iter()
            .all(|op| !op.starts_with("route del"))
    );

    lab.apply(&config);
    assert_eq!(managed_lookups(&lab), 1);
    let ops = lab.operations();
    assert_eq!(
        ops[0],
        "rule del pref 900 from 172.16.5.0/24 lookup 98 protocol 243"
    );
    assert!(lab.host.0.lock().unwrap().rules.contains(&foreign));

    config
        .nat_rules
        .retain(|rule| matches!(rule, NatRule::OneToOne(_)));
    lab.apply(&config);
    assert_eq!(managed_lookups(&lab), 0);
    let ops = lab.operations();
    assert!(ops[0].starts_with("rule del pref 900"));
    assert!(
        ops[1..]
            .iter()
            .all(|op| op.starts_with("route del") && op.ends_with("protocol 243"))
    );
    lab.apply(&config);
    assert!(lab.operations().is_empty());
}

#[test]
fn backup_with_two_exemptions_continues_after_verified_eexist() {
    let lab = Lab::new();
    let mut config = subnet_egress_config();
    second_subnet(&mut config);
    hold_subnet_vip(&lab, true);
    local_gateways(&lab, &["172.16.4.7", "172.16.5.9"]);
    lab.apply(&config);
    assert_eq!(managed_lookups(&lab), 2);

    hold_subnet_vip(&lab, false);
    lab.operations();
    {
        let mut kernel = lab.host.0.lock().unwrap();
        // One exemption vanishes from the dump and reappears immediately
        // before the add, reproducing a concurrent EEXIST.
        kernel
            .rules
            .retain(|row| row["priority"] != 850 || row["dst"] != "172.16.5.9");
        kernel.exemption_eexist_once = true;
    }
    lab.event(OWNER, "BACKUP").unwrap();
    let ops = lab.operations();
    assert_eq!(
        ops.iter()
            .filter(|op| op.starts_with("rule del pref 900"))
            .count(),
        2
    );
    assert!(ops.iter().any(|op| op.starts_with("rule add pref 850")));
    assert_eq!(managed_lookups(&lab), 0);
    lab.event(OWNER, "BACKUP").unwrap();
    assert!(lab.operations().is_empty());
}

#[test]
fn backup_finishes_teardown_even_when_an_exemption_add_fails() {
    let lab = Lab::new();
    let mut config = subnet_egress_config();
    second_subnet(&mut config);
    hold_subnet_vip(&lab, true);
    lab.apply(&config);
    hold_subnet_vip(&lab, false);
    local_gateways(&lab, &["172.16.4.7", "172.16.5.9"]);
    lab.host.0.lock().unwrap().fail_exemption = true;
    assert!(lab.event(OWNER, "BACKUP").is_err());
    assert_eq!(managed_lookups(&lab), 0);
    assert!(
        lab.host
            .0
            .lock()
            .unwrap()
            .routes
            .iter()
            .all(|row| row["protocol"] != TAG)
    );
}

#[test]
fn delayed_subnet_backup_preserves_policy_while_the_egress_vip_is_held() {
    let lab = Lab::new();
    let config = subnet_egress_config();
    hold_subnet_vip(&lab, true);
    lab.apply(&config);
    lab.operations();

    lab.event(OWNER, "BACKUP").unwrap();
    lab.event("pool-a", "BACKUP").unwrap();
    assert_eq!(managed_lookups(&lab), 1);
    assert!(lab.operations().is_empty());
    assert_eq!(
        fs::read_to_string(lab.dir.path().join("vrrp").join(OWNER)).unwrap(),
        "MASTER"
    );
}

#[test]
fn queued_master_cannot_reinstall_subnet_retired_by_apply() {
    let lab = Lab::new();
    let mut config = subnet_egress_config();
    hold_subnet_vip(&lab, true);
    lab.apply(&config);
    assert_eq!(managed_lookups(&lab), 1);
    config.nat_rules.pop();
    config.keepalived_instances.last_mut().unwrap().priority -= 1;
    let (config_started, config_running) = mpsc::channel();
    let (release_config, waiting_config) = mpsc::channel();
    lab.host.0.lock().unwrap().pause_config = Some((config_started, waiting_config));

    std::thread::scope(|threads| {
        let applying = threads.spawn(|| lab.apply(&config));
        config_running.recv_timeout(Duration::from_secs(2)).unwrap();
        let (started, starting) = mpsc::channel();
        let (sent, result) = mpsc::channel();
        let hook = &lab;
        threads.spawn(move || {
            started.send(()).unwrap();
            sent.send(hook.event(OWNER, "MASTER")).unwrap();
        });
        starting.recv().unwrap();
        let early = result.recv_timeout(Duration::from_millis(50));
        release_config.send(()).unwrap();
        applying.join().unwrap();
        assert!(matches!(early, Err(mpsc::RecvTimeoutError::Timeout)));
        result.recv().unwrap().unwrap();
    });
    assert_eq!(managed_lookups(&lab), 0);
}

#[test]
fn current_detects_a_retired_subnet_lookup_with_unchanged_scripts() {
    let lab = Lab::new();
    let mut config = subnet_egress_config();
    config.nat_rules.pop();
    lab.apply(&config);
    assert!(lab.plane().current(SECTION, &config).unwrap().is_some());
    lab.host.0.lock().unwrap().rules.push(json!({
        "priority":900,"src":"172.16.4.0","srclen":24,"table":"98","protocol":TAG
    }));
    assert!(lab.plane().current(SECTION, &config).unwrap().is_none());
    lab.apply(&config);
    assert_eq!(managed_lookups(&lab), 0);
    assert!(lab.plane().current(SECTION, &config).unwrap().is_some());
}

#[test]
fn installs_dynamic_gateway_exemption_before_policy_lookup() {
    let lab = Lab::new();
    let mut config = subnet_egress_config();
    config
        .keepalived_instances
        .last_mut()
        .unwrap()
        .virtual_router_id = 51;
    hold_subnet_vip(&lab, true);
    local_gateways(&lab, &["172.16.4.7"]);
    let NatRule::EgressSnat(snat) = config.nat_rules.last_mut().unwrap() else {
        unreachable!()
    };
    snat.vrf_device = "vrf_renamed".into();
    lab.apply(&config);
    let ops = lab.operations();
    let exemption = ops
        .iter()
        .position(|op| op == "rule add pref 850 to 172.16.4.7/32 lookup 1001 protocol 243");
    let lookup = ops
        .iter()
        .position(|op| op == "rule add pref 900 from 172.16.4.0/24 lookup 98 protocol 243");
    assert!(exemption.unwrap() < lookup.unwrap());
    assert!(
        ops.iter()
            .any(|op| op.contains("dev vrf_renamed scope link table 98"))
    );
    assert!(
        ops.iter()
            .all(|op| !op.contains("table 51") && !op.contains("lookup 51"))
    );
}

#[test]
fn missing_gateway_address_skips_exemption_and_invalid_vrf_blocks_lookup() {
    let lab = Lab::new();
    let mut config = subnet_egress_config();
    hold_subnet_vip(&lab, true);
    lab.apply(&config);
    assert!(lab.operations().iter().all(|op| !op.contains("pref 850")));

    local_gateways(&lab, &["172.16.4.7"]);
    let NatRule::EgressSnat(snat) = config.nat_rules.last_mut().unwrap() else {
        unreachable!()
    };
    snat.vrf_device = "vrf_missing".into();
    let error = lab
        .plane()
        .apply(SECTION, &render(&config, SECTION).unwrap(), &config)
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("no routing table for vrf_missing")
    );
    assert_eq!(managed_lookups(&lab), 0);
}

#[test]
fn master_hook_after_journal_loss_reinstalls_rules_without_an_apply() {
    for corrupt in [false, true] {
        let lab = Lab::new();
        let config = subnet_egress_config();
        // The VIPs are away: the apply records the topology but installs
        // nothing, and the journal is then lost or truncated.
        lab.apply(&config);
        lab.operations();
        let journal = lab.dir.path().join("vrrp.nat-pairs.json");
        if corrupt {
            fs::write(&journal, br#"{"installed":["#).unwrap();
        } else {
            fs::remove_file(&journal).unwrap();
        }
        // The VIPs move here and keepalived announces MASTER with no journal.
        lab.hold_vips(&["10.10.40.101"]);
        hold_subnet_vip(&lab, true);
        lab.operations();
        lab.event("pool-a", "MASTER").unwrap();
        assert!(
            lab.host.0.lock().unwrap().rules.iter().any(|row| {
                row["priority"] == 800 && row["protocol"] == "242" && row["dst"] == "172.16.4.11"
            }),
            "the pref-800 ingress is re-established without an apply"
        );
        assert_eq!(
            managed_lookups(&lab),
            1,
            "the pref-900 subnet lookup is re-established without an apply"
        );
        assert_eq!(
            fs::read_to_string(lab.dir.path().join("vrrp").join("pool-a")).unwrap(),
            "MASTER"
        );
        assert!(journal.exists(), "the journal is rebuilt and recorded");
        // The rebuilt journal serves the next hooks; each instance only needs
        // its own MASTER report to converge, with no new apply.
        lab.event("subnet-egress", "MASTER").unwrap();
        // pool-b holds no VIP: its own report reinstalls its return policy,
        // and the unclaimed return rules from before the journal loss are gone.
        assert!(lab.plane().current(SECTION, &config).unwrap().is_none());
        lab.event("pool-b", "BACKUP").unwrap();
        assert!(lab.plane().current(SECTION, &config).unwrap().is_some());
        let returns = lab
            .host
            .0
            .lock()
            .unwrap()
            .rules
            .iter()
            .filter(|row| row["priority"] == 860 && row["protocol"] == "242")
            .count();
        assert_eq!(returns, 2, "one return rule per guest, none left over");
        lab.operations();
        lab.event("pool-a", "MASTER").unwrap();
        assert!(lab.operations().is_empty(), "a repeated hook is a no-op");
    }
}

#[test]
fn foreign_onlink_default_route_survives_the_legacy_migration() {
    let config = subnet_egress_config();
    let clean_default = json!({"type":"1","dst":"default","gateway":"198.51.100.1",
        "dev":"vmbr1.98","scope":"0","table":"98","protocol":"3","flags":[]});
    let foreign_default = json!({"type":"1","dst":"default","gateway":"198.51.100.1",
        "dev":"vmbr1.98","scope":"0","table":"98","protocol":"3","flags":["onlink"]});
    // `ip route del` selects by destination, gateway, device, table and
    // protocol, so a foreign onlink default sharing the configured gateway
    // and device qualifies for the legacy migration's delete. The deletion
    // identity is ambiguous: the foreign route — and any clean legacy
    // default — must survive and the ambiguity must be reported.
    for (seeded, extra) in [
        (false, vec![foreign_default.clone()]),
        (true, vec![clean_default.clone(), foreign_default.clone()]),
    ] {
        let lab = Lab::new();
        hold_subnet_vip(&lab, true);
        lab.host.0.lock().unwrap().routes.extend(extra);
        let error = lab
            .plane()
            .apply(SECTION, &render(&config, SECTION).unwrap(), &config)
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("legacy routing route overlaps a foreign route")
        );
        let kernel = lab.host.0.lock().unwrap();
        assert!(
            kernel.routes.contains(&foreign_default),
            "a foreign onlink default survives migration"
        );
        assert_eq!(
            kernel.routes.contains(&clean_default),
            seeded,
            "the ambiguous delete preserves the clean legacy default"
        );
    }
}
