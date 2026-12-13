//! Exercises the keepalived policy lifecycle against a stateful IPv4 routing fixture.

use std::fs;
use std::sync::{Arc, Mutex};

use nephos_proto::{
    ConfigSection, DesiredHostConfig, KeepalivedInstance, NatRule, PAIR_ROUTING_VERSION,
};
use serde_json::{Value, json};

use super::super::KeepalivedPlane;
use super::Runtime;
use crate::dataplane::{DataPlane, FileDataPlane, render, testutil::empty_config};
use crate::host::{Host, HostError, Output};

const LINKS: &str = r#"[
    {"ifname":"vmbr0.40","linkinfo":{"info_kind":"vlan"}},
    {"ifname":"vrfvx_labz","master":"vrfbr_labz","linkinfo":{"info_kind":"vxlan","info_data":{"id":4000}}},
    {"ifname":"vrfbr_labz","master":"vrf_labz","linkinfo":{"info_kind":"bridge"}},
    {"ifname":"vrf_labz","linkinfo":{"info_kind":"vrf","info_data":{"table":1001}}},
    {"ifname":"vrf_other","linkinfo":{"info_kind":"vrf","info_data":{"table":10400}}}
]"#;

#[derive(Default)]
struct Kernel {
    rules: Vec<Value>,
    routes: Vec<Value>,
    operations: Vec<String>,
    reloads: usize,
    addresses: Vec<Value>,
    fail_return: bool,
    fail_route_inventory: bool,
    ambiguous_vrf: bool,
}

#[derive(Clone, Default)]
struct FixtureHost(Arc<Mutex<Kernel>>);

fn output(stdout: String) -> Output {
    Output {
        success: true,
        stdout,
        stderr: String::new(),
    }
}

impl Host for FixtureHost {
    fn run(&self, program: &str, args: &[&str], _: Option<&[u8]>) -> Result<Output, HostError> {
        let mut kernel = self.0.lock().unwrap();
        if program == "systemctl" {
            kernel.reloads += 1;
        }
        if matches!(program, "getent" | "keepalived" | "systemctl") {
            return Ok(output(String::new()));
        }
        assert_eq!(program, "ip");
        let stdout = match args {
            ["-4", "-j", "-d", "-N", "rule", "show"] => json!(kernel.rules).to_string(),
            ["-4", "-j", "-d", "-N", "route", "show", "table", "all"]
                if kernel.fail_route_inventory =>
            {
                return Err(HostError::Failed {
                    program: "ip".to_owned(),
                    code: 1,
                    stderr: "route inventory failed".to_owned(),
                });
            }
            ["-4", "-j", "-d", "-N", "route", "show", "table", "all"]
            | ["-4", "-j", "-N", "route", "show", "table", "all"] => {
                json!(kernel.routes).to_string()
            }
            ["-j", "-d", "link", "show", "type", "vrf"] => {
                let links: Vec<Value> = serde_json::from_str(LINKS).unwrap();
                json!(&links[3..]).to_string()
            }
            ["-j", "-d", "link", "show"] if kernel.ambiguous_vrf => {
                let mut links: Vec<Value> = serde_json::from_str(LINKS).unwrap();
                let mut tunnel = links[1].clone();
                tunnel["ifname"] = json!("vrfvx_other");
                links.push(tunnel);
                json!(links).to_string()
            }
            ["-j", "-d", "link", "show"] => LINKS.to_owned(),
            ["vrf", "show", "vrf_labz"] => "vrf_labz 1001\n".to_owned(),
            ["-4", "-j", "addr", "show"] => json!(kernel.addresses).to_string(),
            ["-4", "route", "flush", "table", "98"] => {
                kernel.operations.push(args[1..].join(" "));
                assert!(kernel.rules.iter().all(|row| row["table"] != "98"));
                kernel.routes.retain(|row| row["table"] != "98");
                String::new()
            }
            [
                "-4",
                object @ ("rule" | "route"),
                op @ ("add" | "del"),
                fields @ ..,
            ] => {
                kernel.operations.push(args[1..].join(" "));
                if kernel.fail_return && fields.starts_with(&["pref", "860"]) && *op == "add" {
                    return Err(HostError::Failed {
                        program: "ip".to_owned(),
                        code: 2,
                        stderr: "return lookup failed".to_owned(),
                    });
                }
                let (rows, entry) = if *object == "rule" {
                    (&mut kernel.rules, rule(fields))
                } else {
                    (&mut kernel.routes, route(fields))
                };
                if *op == "add" {
                    assert!(!rows.contains(&entry), "duplicate {args:?}");
                    rows.push(entry);
                } else {
                    let index = rows
                        .iter()
                        .position(|row| row == &entry)
                        .unwrap_or_else(|| panic!("deleting absent entry with {args:?}"));
                    rows.remove(index);
                }
                String::new()
            }
            _ => panic!("unexpected host call {args:?}"),
        };
        Ok(output(stdout))
    }
}

fn rule(args: &[&str]) -> Value {
    match args {
        [
            "pref",
            "900",
            "from",
            subnet,
            "lookup",
            "98",
            "protocol",
            "0",
        ] => {
            json!({"priority":900,"src":subnet.trim_end_matches("/24"),"srclen":24,"table":"98","protocol":"0"})
        }
        [
            "pref",
            "860",
            "from",
            guest,
            "fwmark",
            "0x80000000/0x80000000",
            "lookup",
            table,
            "realms",
            realm,
            "protocol",
            protocol,
        ] => json!({"priority":860,"src":guest.trim_end_matches("/32"),"fwmark":"0x80000000",
                "fwmask":"0x80000000","table":table,"flow_to":realm,"protocol":protocol}),
        [
            "pref",
            "801",
            "iif",
            dev,
            "to",
            guest,
            "prohibit",
            "protocol",
            protocol,
        ] => json!({"priority":801,"src":"all","iif":dev,"dst":guest.trim_end_matches("/32"),
                "action":"8","protocol":protocol}),
        [
            "pref",
            "800",
            "iif",
            dev,
            "to",
            guest,
            "lookup",
            table,
            "suppress_prefixlength",
            "0",
            "realms",
            realm,
            "protocol",
            protocol,
        ] => json!({"priority":800,"src":"all","iif":dev,"dst":guest.trim_end_matches("/32"),
                "table":table,"flow_to":realm,"suppress_prefixlen":0,"protocol":protocol}),
        _ => panic!("unexpected rule {args:?}"),
    }
}

fn route(args: &[&str]) -> Value {
    match args {
        ["throw", dst, "table", table, "protocol", protocol] => {
            json!({"type":"9","dst":dst,"table":table,"scope":"0","protocol":protocol,"flags":[]})
        }
        [
            dst,
            "dev",
            dev,
            "scope",
            "link",
            "table",
            table,
            "protocol",
            protocol,
        ] => {
            json!({"type":"1","dst":dst,"table":table,"scope":"253","dev":dev,"protocol":protocol,"flags":[]})
        }
        [
            "default",
            "via",
            gateway,
            "dev",
            dev,
            "table",
            table,
            "protocol",
            protocol,
        ] => json!({"type":"1","dst":"default","table":table,"scope":"0","dev":dev,
                "gateway":gateway,"protocol":protocol,"flags":[]}),
        _ => panic!("unexpected route {args:?}"),
    }
}

fn config() -> DesiredHostConfig {
    let mut config = empty_config();
    config.protocol_version = PAIR_ROUTING_VERSION;
    config.vpc_firewalls = Some(Vec::new());
    for (n, name) in [(1, "pool-a"), (2, "pool-b")] {
        let vip = format!("10.10.40.10{n}");
        config.nat_rules.push(
            serde_json::from_value(json!({
                "type": "one_to_one",
                "ip_id": format!("01936f8a-0000-7000-8000-00000000000{n}"),
                "vm_id": format!("01936f8a-0000-7000-8000-00000000001{n}"),
                "vpc_id": "01936f8a-0000-7000-8000-000000000003",
                "public_address": vip,
                "private_address": format!("172.16.4.1{n}"),
                "vrf_id": 4000,
                "public_interface": "vmbr0.40",
                "routing": {
                    "pool_subnet": "10.10.40.0/24",
                    "pool_gateway": "10.10.40.1",
                    "vpc_subnets": ["172.16.4.0", "172.16.5.0"]
                }
            }))
            .unwrap(),
        );
        config.keepalived_instances.push(KeepalivedInstance {
            name: name.to_owned(),
            interface: "vmbr0.40".to_owned(),
            virtual_router_id: 40 + n,
            priority: 150,
            virtual_addresses: vec![vip.parse().unwrap()],
        });
    }
    config
}

const SECTION: ConfigSection = ConfigSection::Keepalived;

struct Lab {
    dir: tempfile::TempDir,
    host: FixtureHost,
}

impl Lab {
    fn new() -> Self {
        let host = FixtureHost::default();
        let mut kernel = host.0.lock().unwrap();
        kernel
            .routes
            .push(json!({"type":"1","dst":"default","table":"98","protocol":"3"}));
        kernel.rules.extend([
            json!({"src":"all","priority":850,"dst":"172.16.4.1","table":"1001","protocol":"3"}),
            json!({"src":"all","priority":800,"dst":"172.16.4.11","table":"1001","protocol":"3"}),
            json!({"src":"all","priority":900,"srclen":24,"table":"98","protocol":"3"}),
        ]);
        drop(kernel);
        Self {
            dir: tempfile::tempdir().unwrap(),
            host,
        }
    }

    fn plane(&self) -> KeepalivedPlane<FileDataPlane, FixtureHost> {
        let dir = self.dir.path();
        KeepalivedPlane::with_host(
            FileDataPlane::new(dir.to_owned()),
            self.host.clone(),
            dir.join("keepalived.conf"),
            dir.join("vrrp"),
            dir.join("sbin"),
        )
    }

    fn apply(&self, config: &DesiredHostConfig) {
        self.plane()
            .apply(SECTION, &render(config, SECTION).unwrap(), config)
            .unwrap();
    }

    fn event(&self, instance: &str, state: &str) -> Result<(), crate::dataplane::DataPlaneError> {
        Runtime::new(&self.dir.path().join("vrrp")).event(&self.host, instance, state)
    }

    fn hold_vips(&self, vips: &[&str]) {
        let addresses: Vec<_> = vips.iter().map(|vip| json!({"local": vip})).collect();
        self.host.0.lock().unwrap().addresses =
            vec![json!({"ifname":"vmbr0.40", "addr_info": addresses})];
    }

    fn operations(&self) -> Vec<String> {
        std::mem::take(&mut self.host.0.lock().unwrap().operations)
    }
}

#[test]
fn master_installs_ordered_policy_and_repeated_events_are_noops() {
    let lab = Lab::new();
    lab.apply(&config());
    assert!(lab.operations().is_empty());
    lab.hold_vips(&["10.10.40.101"]);
    lab.event("pool-a", "MASTER").unwrap();
    assert_eq!(
        lab.operations(),
        [
            "route add throw 172.16.4.0/24 table 10401 protocol 242",
            "route add throw 172.16.5.0/24 table 10401 protocol 242",
            "route add 10.10.40.0/24 dev vmbr0.40 scope link table 10401 protocol 242",
            "route add default via 10.10.40.1 dev vmbr0.40 table 10401 protocol 242",
            "rule add pref 860 from 172.16.4.11/32 fwmark 0x80000000/0x80000000 lookup 10401 realms 4000 protocol 242",
            "rule add pref 801 iif vmbr0.40 to 172.16.4.11/32 prohibit protocol 242",
            "rule add pref 800 iif vmbr0.40 to 172.16.4.11/32 lookup 1001 suppress_prefixlength 0 realms 4000 protocol 242",
        ]
    );
    lab.event("pool-a", "MASTER").unwrap();
    assert!(lab.operations().is_empty());
    for state in ["master", "backup", "fault"] {
        let script =
            fs::read_to_string(lab.dir.path().join(format!("sbin/pool-a-{state}.sh"))).unwrap();
        assert!(script.contains("keepalived-pairs"));
        assert!(script.contains(&format!("'pool-a' {}", state.to_ascii_uppercase())));
    }
}

#[test]
fn pair_hooks_use_the_installed_agent_path() {
    let lab = Lab::new();
    lab.apply(&config());
    let running_binary = std::env::current_exe().unwrap();
    for state in ["master", "backup", "fault"] {
        let script =
            fs::read_to_string(lab.dir.path().join(format!("sbin/pool-a-{state}.sh"))).unwrap();
        assert!(script.contains("'/usr/local/bin/nephos-node' keepalived-pairs"));
        assert!(!script.contains(running_binary.to_str().unwrap()));
    }
}

#[test]
fn delayed_backup_leaves_master_state_and_pair_policy_in_place() {
    let lab = Lab::new();
    let config = config();
    lab.apply(&config);
    lab.hold_vips(&["10.10.40.101"]);
    lab.event("pool-a", "MASTER").unwrap();
    assert!(
        lab.operations()
            .iter()
            .any(|op| op.starts_with("rule add pref 800"))
    );

    lab.event("pool-a", "BACKUP").unwrap();
    let state = lab.dir.path().join("vrrp/pool-a");
    assert_eq!(fs::read_to_string(&state).unwrap(), "MASTER");
    assert!(lab.operations().is_empty());
    assert!(lab.plane().current(SECTION, &config).unwrap().is_some());

    lab.hold_vips(&[]);
    lab.event("pool-a", "BACKUP").unwrap();
    assert!(lab.operations()[0].starts_with("rule del pref 800"));
    lab.event("pool-a", "MASTER").unwrap();
    assert_eq!(fs::read_to_string(state).unwrap(), "BACKUP");
    assert!(lab.operations().is_empty());
}

#[test]
fn changes_and_removal_while_master_keep_the_other_pair_and_shared_routes() {
    let lab = Lab::new();
    let mut config = config();
    lab.apply(&config);
    lab.hold_vips(&["10.10.40.101", "10.10.40.102"]);
    lab.event("pool-a", "MASTER").unwrap();
    lab.event("pool-b", "MASTER").unwrap();
    assert_eq!(
        lab.operations()
            .iter()
            .filter(|op| op.starts_with("route add"))
            .count(),
        4
    );

    let NatRule::OneToOne(a) = &mut config.nat_rules[0] else {
        unreachable!()
    };
    a.private_address = "172.16.5.11".parse().unwrap();
    assert!(lab.plane().current(SECTION, &config).unwrap().is_none());
    lab.apply(&config);
    let changes = lab.operations();
    assert!(changes[0].starts_with("rule del pref 800"));
    assert!(
        changes
            .iter()
            .all(|op| op.starts_with("rule") && !op.contains("172.16.4.12"))
    );
    assert_eq!(
        lab.host.0.lock().unwrap().reloads,
        1,
        "pair change leaves VRRP running"
    );

    config.nat_rules.remove(0);
    config.keepalived_instances.remove(0);
    lab.apply(&config);
    let removed = lab.operations();
    assert_eq!(removed.len(), 3);
    assert!(removed.iter().all(|op| op.contains("172.16.5.11/32")));
    assert_eq!(lab.host.0.lock().unwrap().routes.len(), 5);
    lab.event("pool-a", "MASTER").unwrap();
    assert!(
        lab.operations().is_empty(),
        "a stale hook cannot revive the removed pair"
    );
}

#[test]
fn backup_and_fault_withdraw_only_the_affected_instance() {
    let lab = Lab::new();
    lab.apply(&config());
    lab.hold_vips(&["10.10.40.101", "10.10.40.102"]);
    lab.event("pool-a", "MASTER").unwrap();
    lab.event("pool-b", "MASTER").unwrap();
    lab.operations();
    for (instance, state, vips) in [
        ("pool-a", "BACKUP", &["10.10.40.102"][..]),
        ("pool-b", "FAULT", &[][..]),
    ] {
        lab.hold_vips(vips);
        lab.event(instance, state).unwrap();
        let ops = lab.operations();
        assert!(ops[0].starts_with("rule del pref 800"));
        assert!(ops[1].starts_with("rule del pref 801"));
        assert!(ops[2].starts_with("rule del pref 860"));
        assert_eq!(ops.len(), if state == "BACKUP" { 3 } else { 7 });
        lab.event(instance, state).unwrap();
        assert!(lab.operations().is_empty());
    }
    let kernel = lab.host.0.lock().unwrap();
    assert_eq!(kernel.rules.len(), 3, "foreign rules survive teardown");
    assert_eq!(
        kernel.routes.len(),
        1,
        "subnet egress route survives teardown"
    );
}

#[test]
fn restart_repairs_missing_lookups_and_vip_loss_closes_ingress() {
    let lab = Lab::new();
    let config = config();
    lab.apply(&config);
    lab.hold_vips(&["10.10.40.101"]);
    lab.event("pool-a", "MASTER").unwrap();
    lab.operations();

    fs::write(lab.dir.path().join("vrrp/pool-a"), "BACKUP").unwrap();
    lab.host
        .0
        .lock()
        .unwrap()
        .rules
        .retain(|row| row["priority"] != 860);
    let restarted = lab.plane();
    assert!(restarted.current(SECTION, &config).unwrap().is_none());
    lab.apply(&config);
    assert_eq!(
        lab.operations()
            .iter()
            .map(|op| op.split_whitespace().take(4).collect::<Vec<_>>().join(" "))
            .collect::<Vec<_>>(),
        [
            "rule del pref 800",
            "rule add pref 860",
            "rule add pref 800"
        ]
    );
    assert_eq!(lab.host.0.lock().unwrap().reloads, 1);
    assert!(restarted.current(SECTION, &config).unwrap().is_some());

    lab.host.0.lock().unwrap().addresses[0]["ifname"] = json!("vmbr0.50");
    assert!(restarted.current(SECTION, &config).unwrap().is_none());
    lab.apply(&config);
    let ops = lab.operations();
    assert!(ops[0].starts_with("rule del pref 800"));
    assert!(ops.iter().all(|op| op.contains(" del ")));
}

#[test]
fn a_failed_return_lookup_never_enables_ingress() {
    let lab = Lab::new();
    lab.apply(&config());
    lab.hold_vips(&["10.10.40.101"]);
    lab.host.0.lock().unwrap().fail_return = true;
    assert!(lab.event("pool-a", "MASTER").is_err());
    assert!(
        lab.operations()
            .iter()
            .all(|op| !op.starts_with("rule add pref 800"))
    );
    assert_eq!(lab.host.0.lock().unwrap().routes.len(), 1);

    lab.host.0.lock().unwrap().fail_return = false;
    lab.apply(&config());
    assert!(
        lab.operations()
            .last()
            .unwrap()
            .starts_with("rule add pref 800")
    );
}

#[test]
fn missing_and_ambiguous_topology_closes_an_existing_pair() {
    let lab = Lab::new();
    let mut config = config();
    lab.apply(&config);
    lab.hold_vips(&["10.10.40.101"]);
    lab.event("pool-a", "MASTER").unwrap();
    lab.operations();

    lab.host.0.lock().unwrap().ambiguous_vrf = true;
    assert!(lab.event("pool-a", "MASTER").is_err());
    assert!(lab.operations().iter().all(|op| op.contains(" del ")));
    lab.host.0.lock().unwrap().ambiguous_vrf = false;
    lab.event("pool-a", "MASTER").unwrap();
    lab.operations();

    let NatRule::OneToOne(a) = &mut config.nat_rules[0] else {
        unreachable!()
    };
    a.routing = None;
    let result = lab
        .plane()
        .apply(SECTION, &render(&config, SECTION).unwrap(), &config);
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("missing configured pool")
    );
    let ops = lab.operations();
    assert_eq!(ops.len(), 7);
    assert!(ops[0].starts_with("rule del pref 800"));
}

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

#[test]
fn pair_hooks_leave_subnet_egress_and_gateway_exemption_with_their_vip() {
    let lab = Lab::new();
    let config = subnet_egress_config();
    lab.apply(&config);
    let script_dir = lab.dir.path().join("sbin");
    let master = fs::read_to_string(script_dir.join("subnet-egress-master.sh")).unwrap();
    let backup = fs::read_to_string(script_dir.join("subnet-egress-backup.sh")).unwrap();
    let pair_backup = fs::read_to_string(script_dir.join("pool-a-backup.sh")).unwrap();
    assert!(master.contains("lookup 98"));
    assert!(master.contains("rule add pref 850"));
    assert!(backup.contains("rule add pref 850"));
    assert!(pair_backup.contains("keepalived-pairs"));
    assert!(!pair_backup.contains("rule flush pref 900"));
    assert!(!pair_backup.contains("rule del pref 850"));
}

#[test]
fn backup_retains_subnet_policy_cleanup_after_the_last_snat_is_removed() {
    let lab = Lab::new();
    let mut config = subnet_egress_config();
    lab.apply(&config);
    config
        .nat_rules
        .retain(|rule| matches!(rule, NatRule::OneToOne(_)));
    assert!(lab.plane().current(SECTION, &config).unwrap().is_none());
    lab.apply(&config);

    let backup = fs::read_to_string(lab.dir.path().join("sbin/subnet-egress-backup.sh")).unwrap();
    assert!(backup.contains(
        "ip -4 rule flush pref 900 lookup 98 protocol 0 || exit 1; ip route flush table 98"
    ));
    assert!(!backup.contains("rule add pref 850"));
    assert!(lab.plane().current(SECTION, &config).unwrap().is_some());
}

#[test]
fn apply_retires_every_removed_subnet_lookup_before_flushing_egress() {
    let lab = Lab::new();
    let mut config = subnet_egress_config();
    let NatRule::EgressSnat(mut second) = config.nat_rules.last().unwrap().clone() else {
        unreachable!();
    };
    second.subnet = "172.16.5.0".parse().unwrap();
    second.subnet_id = "01936f8a-0000-7000-8000-000000000005".parse().unwrap();
    config.nat_rules.push(NatRule::EgressSnat(second));
    lab.apply(&config);
    fs::write(lab.dir.path().join("vrrp/subnet-egress"), "MASTER").unwrap();
    let mut kernel = lab.host.0.lock().unwrap();
    kernel
        .addresses
        .push(json!({"ifname":"vmbr1.98","addr_info":[{"local":"198.51.100.10"}]}));
    kernel.rules.retain(|row| row["priority"] != 900);
    let foreign =
        json!({"priority":900,"src":"172.16.4.0","srclen":24,"table":"99","protocol":"0"});
    kernel.rules.push(foreign.clone());
    for subnet in ["172.16.4.0", "172.16.5.0"] {
        kernel
            .rules
            .push(json!({"priority":900,"src":subnet,"srclen":24,"table":"98","protocol":"0"}));
    }
    drop(kernel);

    let removed = config.nat_rules.pop().unwrap();
    lab.apply(&config);
    assert_eq!(
        lab.operations(),
        ["rule del pref 900 from 172.16.5.0/24 lookup 98 protocol 0"]
    );
    assert_eq!(lab.host.0.lock().unwrap().routes.len(), 1);
    config.nat_rules.push(removed);
    lab.apply(&config);
    lab.host.0.lock().unwrap().rules.push(json!({
        "priority":900,"src":"172.16.5.0","srclen":24,"table":"98","protocol":"0"
    }));

    config
        .nat_rules
        .retain(|rule| matches!(rule, NatRule::OneToOne(_)));
    lab.apply(&config);
    assert_eq!(
        lab.operations(),
        [
            "rule del pref 900 from 172.16.4.0/24 lookup 98 protocol 0",
            "rule del pref 900 from 172.16.5.0/24 lookup 98 protocol 0",
            "route flush table 98",
        ]
    );
    let kernel = lab.host.0.lock().unwrap();
    assert!(kernel.rules.contains(&foreign));
    assert!(kernel.routes.is_empty());
    drop(kernel);
    lab.apply(&config);
    assert!(lab.operations().is_empty());
}

#[test]
fn apply_reports_observed_vip_loss_without_a_hook() {
    let lab = Lab::new();
    let config = config();
    lab.hold_vips(&["10.10.40.101"]);
    lab.apply(&config);
    let state = lab.dir.path().join("vrrp/pool-a");
    fs::write(&state, "MASTER").unwrap();
    lab.operations();

    lab.hold_vips(&[]);
    assert!(lab.plane().current(SECTION, &config).unwrap().is_none());
    lab.apply(&config);
    assert_eq!(fs::read_to_string(&state).unwrap(), "BACKUP");
    assert!(lab.operations()[0].starts_with("rule del pref 800"));
    fs::write(&state, "MASTER").unwrap();
    assert!(lab.plane().current(SECTION, &config).unwrap().is_none());
    lab.apply(&config);
    assert!(lab.operations().is_empty());
    assert!(lab.plane().current(SECTION, &config).unwrap().is_some());
}

#[test]
fn missing_journal_recovers_shared_return_table_before_vip_loss() {
    let lab = Lab::new();
    let config = config();
    let journal = lab.dir.path().join("vrrp.nat-pairs.json");
    lab.hold_vips(&["10.10.40.101", "10.10.40.102"]);
    lab.apply(&config);
    lab.operations();

    fs::remove_file(&journal).unwrap();
    lab.host.0.lock().unwrap().fail_route_inventory = true;
    assert!(
        lab.plane()
            .apply(SECTION, &render(&config, SECTION).unwrap(), &config)
            .is_err()
    );
    assert!(!journal.exists());
    lab.host.0.lock().unwrap().fail_route_inventory = false;
    lab.apply(&config);
    assert!(
        lab.operations().is_empty(),
        "reuse the live table and its rules"
    );

    fs::remove_file(&journal).unwrap();
    lab.hold_vips(&[]);
    lab.apply(&config);
    let ops = lab.operations();
    assert_eq!(ops.len(), 10);
    assert!(ops[0].starts_with("rule del pref 800"));
    let kernel = lab.host.0.lock().unwrap();
    assert!(
        kernel
            .rules
            .iter()
            .chain(&kernel.routes)
            .all(|row| row["protocol"] != "242")
    );
    assert_eq!(kernel.rules.len(), 3);
    assert_eq!(kernel.routes.len(), 1);
}

#[test]
fn invalid_instance_and_interface_names_are_rejected_before_writing_artifacts() {
    for (name, interface) in [
        ("../outside", "vmbr0.40"),
        ("pool-a", "vmbr0/40"),
        ("pool-a", ".."),
    ] {
        let lab = Lab::new();
        let mut config = config();
        config.keepalived_instances[0].name = name.to_owned();
        config.keepalived_instances[0].interface = interface.to_owned();
        let result = lab
            .plane()
            .apply(SECTION, &render(&config, SECTION).unwrap(), &config);
        assert!(result.is_err());
        assert!(!lab.dir.path().join("keepalived.conf").exists());
        assert!(!lab.dir.path().join("sbin").exists());
        assert!(!lab.dir.path().join("outside").exists());
        assert_eq!(lab.host.0.lock().unwrap().reloads, 0);
    }
}
