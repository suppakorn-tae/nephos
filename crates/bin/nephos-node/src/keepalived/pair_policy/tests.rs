//! Exercises the keepalived policy lifecycle against a stateful IPv4 routing fixture.

use std::fs;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

mod hairpin;
mod regressions;
mod return_policy;
mod subnet;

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
    fail_config_test: bool,
    fail_nft: bool,
    lose_vips_on_nft_failure: bool,
    nft: String,
    fail_delete_guest: Option<&'static str>,
    fail_ingress_delete: bool,
    exemption_eexist_once: bool,
    fail_exemption: bool,
    ignore_subnet_delete_once: bool,
    late_vrf: bool,
    detailed_read: bool,
    pause_config: Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>,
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
    fn run(&self, program: &str, args: &[&str], stdin: Option<&[u8]>) -> Result<Output, HostError> {
        let mut kernel = self.0.lock().unwrap();
        if program == "keepalived" {
            let pause = kernel.pause_config.take();
            let failed = kernel.fail_config_test;
            drop(kernel);
            if let Some((started, release)) = pause {
                started.send(()).unwrap();
                release.recv_timeout(Duration::from_secs(5)).unwrap();
            }
            return if failed {
                Err(failed_command(program, "config test rejected"))
            } else {
                Ok(output(String::new()))
            };
        }
        if program == "sysctl" {
            return Ok(output("net.ipv4.ip_forward = 1".to_owned()));
        }
        if program == "nft" {
            return match args {
                ["-c", "-f", "-"] => Ok(output(String::new())),
                ["-f", "-"] if kernel.fail_nft => {
                    if kernel.lose_vips_on_nft_failure {
                        kernel.addresses.clear();
                    }
                    Err(failed_command(program, "transaction rejected"))
                }
                ["-f", "-"] => {
                    kernel.operations.push("nft replace".to_owned());
                    kernel.nft = String::from_utf8(stdin.unwrap().to_vec()).unwrap();
                    Ok(output(String::new()))
                }
                ["list", "table", "inet", "nephos"] => Ok(output(kernel.nft.clone())),
                _ => panic!("unexpected nft call {args:?}"),
            };
        }
        if program == "systemctl" {
            kernel.reloads += 1;
        }
        if matches!(program, "getent" | "systemctl") {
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
                let mut vrfs = links[3..].to_vec();
                if kernel.late_vrf && kernel.detailed_read {
                    vrfs.push(json!({"ifname":"vrf_new","linkinfo":{"info_kind":"vrf","info_data":{"table":10401}}}));
                }
                json!(vrfs).to_string()
            }
            ["-j", "-d", "link", "show"] if kernel.ambiguous_vrf => {
                let mut links: Vec<Value> = serde_json::from_str(LINKS).unwrap();
                let mut tunnel = links[1].clone();
                tunnel["ifname"] = json!("vrfvx_other");
                links.push(tunnel);
                json!(links).to_string()
            }
            ["-j", "-d", "link", "show"] => {
                kernel.detailed_read = true;
                LINKS.to_owned()
            }
            ["vrf", "show", dev @ ("vrf_labz" | "vrf_renamed")] => format!("{dev} 1001\n"),
            ["vrf", "show", _] => String::new(),
            ["-4", "-j", "addr", "show"] => json!(kernel.addresses).to_string(),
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
                if *op == "del"
                    && fields.starts_with(&["pref", "800"])
                    && kernel.fail_ingress_delete
                {
                    return Err(failed_command(program, "ingress delete failed"));
                }
                if *op == "del"
                    && fields.starts_with(&["pref", "801"])
                    && kernel
                        .fail_delete_guest
                        .is_some_and(|guest| fields.contains(&guest))
                {
                    return Err(failed_command(program, "prohibit delete failed"));
                }
                if *op == "add" && fields.starts_with(&["pref", "850"]) && kernel.fail_exemption {
                    return Err(failed_command(program, "exemption add failed"));
                }
                if *op == "del"
                    && fields.starts_with(&["pref", "900"])
                    && std::mem::take(&mut kernel.ignore_subnet_delete_once)
                {
                    return Ok(output(String::new()));
                }
                if *op == "add"
                    && fields.starts_with(&["pref", "850"])
                    && std::mem::take(&mut kernel.exemption_eexist_once)
                {
                    kernel.rules.push(rule(fields));
                    return Err(failed_command(program, "RTNETLINK answers: File exists"));
                }
                let (rows, entry) = if *object == "rule" {
                    (&mut kernel.rules, rule(fields))
                } else {
                    (&mut kernel.routes, route(fields))
                };
                if *op == "add" {
                    if rows.contains(&entry)
                        || (*object == "route"
                            && rows.iter().any(|row| {
                                row["table"] == entry["table"]
                                    && row["dst"] == entry["dst"]
                                    && row["metric"] == entry["metric"]
                            }))
                    {
                        return Err(failed_command(program, "RTNETLINK answers: File exists"));
                    }
                    rows.push(entry);
                } else {
                    // `ip route del` selects by the attributes the command
                    // names — destination, table, gateway, device and
                    // protocol. Flags such as onlink are not part of the
                    // selection, so a route carrying them also qualifies for
                    // the delete.
                    let index = if *object == "route" {
                        rows.iter().position(|row| {
                            ["dst", "table", "gateway", "dev", "protocol"]
                                .into_iter()
                                .all(|field| {
                                    entry
                                        .get(field)
                                        .is_none_or(|value| row.get(field) == Some(value))
                                })
                        })
                    } else {
                        rows.iter().position(|row| row == &entry)
                    };
                    if let Some(index) = index {
                        rows.remove(index);
                    } else {
                        return Err(failed_command(
                            program,
                            "RTNETLINK answers: No such file or directory",
                        ));
                    }
                }
                String::new()
            }
            _ => panic!("unexpected host call {args:?}"),
        };
        Ok(output(stdout))
    }
}

fn failed_command(program: &str, stderr: &str) -> HostError {
    HostError::Failed {
        program: program.to_owned(),
        code: 2,
        stderr: stderr.to_owned(),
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
            protocol,
        ] => {
            json!({"priority":900,"src":subnet.trim_end_matches("/24"),"srclen":24,"table":"98","protocol":protocol})
        }
        [
            "pref",
            "850",
            "to",
            address,
            "lookup",
            table,
            "protocol",
            protocol,
        ] => {
            json!({"priority":850,"src":"all","dst":address.trim_end_matches("/32"),"table":table,"protocol":protocol})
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
            "840",
            "fwmark",
            "0x40000000/0x40000000",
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
        ] => {
            json!({"priority":840,"src":"all","fwmark":"0x40000000","fwmask":"0x40000000","dst":guest.trim_end_matches("/32"),"table":table,"flow_to":realm,"suppress_prefixlen":0,"protocol":protocol})
        }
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
            .push(json!({"type":"1","dst":"192.0.2.0/24","table":"98","protocol":"3"}));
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
        self.wrap(FileDataPlane::new(self.dir.path().to_owned()))
    }

    fn wrap<D: DataPlane>(&self, inner: D) -> KeepalivedPlane<D, FixtureHost> {
        let dir = self.dir.path();
        KeepalivedPlane::with_host(
            inner,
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
    // The return policy — reply rule plus its managed return table — installs
    // on this non-owner at first apply, for both pairs; the ingress entry paths
    // stay closed until the node holds the VIP.
    assert_eq!(
        lab.operations(),
        [
            "route add throw 172.16.4.0/24 table 10401 protocol 242",
            "route add throw 172.16.5.0/24 table 10401 protocol 242",
            "route add 10.10.40.0/24 dev vmbr0.40 scope link table 10401 protocol 242",
            "route add default via 10.10.40.1 dev vmbr0.40 table 10401 protocol 242",
            "rule add pref 860 from 172.16.4.11/32 fwmark 0x80000000/0x80000000 lookup 10401 realms 4000 protocol 242",
            "rule add pref 860 from 172.16.4.12/32 fwmark 0x80000000/0x80000000 lookup 10401 realms 4000 protocol 242",
        ]
    );
    lab.hold_vips(&["10.10.40.101"]);
    lab.event("pool-a", "MASTER").unwrap();
    // Becoming the VIP owner opens only the ingress entry paths, in order.
    assert_eq!(
        lab.operations(),
        [
            "rule add pref 801 iif vmbr0.40 to 172.16.4.11/32 prohibit protocol 242",
            "rule add pref 800 iif vmbr0.40 to 172.16.4.11/32 lookup 1001 suppress_prefixlength 0 realms 4000 protocol 242",
            "rule add pref 840 fwmark 0x40000000/0x40000000 to 172.16.4.11/32 lookup 1001 suppress_prefixlength 0 realms 4000 protocol 242",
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
    assert_eq!(removed.len(), 4);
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
        // Losing the VIP withdraws only this instance's ingress entry paths;
        // its return policy stays so the guest's reply still finds the pool.
        assert!(ops[0].starts_with("rule del pref 800"));
        assert!(ops[1].starts_with("rule del pref 840"));
        assert!(ops[2].starts_with("rule del pref 801"));
        assert_eq!(ops.len(), 3, "{instance} {state} withdraws only ingress");
        lab.event(instance, state).unwrap();
        assert!(lab.operations().is_empty());
    }
    let kernel = lab.host.0.lock().unwrap();
    // Both return rules (860) and their managed table routes survive, alongside
    // the foreign rules and the subnet egress route.
    assert_eq!(kernel.rules.len(), 5, "foreign and return rules survive");
    assert_eq!(
        kernel.routes.len(),
        5,
        "subnet egress and return routes survive"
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
            "rule del pref 840",
            "rule add pref 860",
            "rule add pref 800",
            "rule add pref 840"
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
    let ops = lab.operations();
    assert!(ops.iter().any(|op| op.starts_with("rule add pref 800")));
    assert!(ops.last().unwrap().starts_with("rule add pref 840"));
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
    assert_eq!(ops.len(), 8);
    assert!(ops[0].starts_with("rule del pref 800"));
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
    lab.apply(&config);
    assert!(
        lab.operations().is_empty(),
        "reuse the live table and its rules"
    );

    fs::remove_file(&journal).unwrap();
    lab.hold_vips(&[]);
    lab.apply(&config);
    let ops = lab.operations();
    assert_eq!(ops.len(), 12);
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
