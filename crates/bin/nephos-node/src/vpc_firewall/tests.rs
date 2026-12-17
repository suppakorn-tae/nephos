//! FakeHost coverage of the desired-config path and nft reconciliation.

use nephos_proto::ApplyOutcome;

use super::*;
use crate::cycle::{Agent, CycleOutcome};
use crate::dataplane::{FileDataPlane, testutil::empty_config};
use crate::host::{FakeHost, HostError, Output};
use crate::state::StateDir;
use crate::tests::FakePanel;

const RULESET: &str = r#"table ip nephos_vpc {
    chain forward_out {
        type filter hook forward priority -10; policy accept;
        ip saddr 172.16.4.0/24 jump vpc_01936f8a000070008000000000000003_out
    }
    chain forward_in {
        type filter hook forward priority -9; policy accept;
        ip daddr 172.16.4.0/24 jump vpc_01936f8a000070008000000000000003_in
    }
    chain vpc_01936f8a000070008000000000000003_out {
        ct state established accept
        ct state related accept
        ip daddr 192.0.2.0/24 udp dport 53-54 reject
        accept
    }
    chain vpc_01936f8a000070008000000000000003_in {
        ct state established accept
        ct state related accept
        ip saddr 198.51.100.1 tcp dport 22 accept
        ip protocol 1 drop
        iifname "nx000004" goto vpc_01936f8a000070008000000000000003_inside
        iifname "vrf_nx000003" goto vpc_01936f8a000070008000000000000003_inside
        iifname "fwbr*" goto vpc_01936f8a000070008000000000000003_inside
        drop
    }
    chain vpc_01936f8a000070008000000000000003_inside {
        ip saddr 172.16.4.0/24 accept
        drop
    }
}
"#;

const EMPTY: &str = "table ip nephos_vpc {\n}\n";

fn config() -> DesiredHostConfig {
    let mut config = empty_config();
    config.protocol_version = nephos_proto::VPC_FIREWALL_VERSION;
    config.vpc_firewalls = Some(serde_json::from_value(serde_json::json!([{
        "vpc_id": "01936f8a-0000-7000-8000-000000000003",
        "subnets": ["172.16.4.0"],
        "interfaces": ["vrf_nx000003", "nx000004"],
        "inbound": [
            {"action": "accept", "protocol": "tcp", "peer_cidr": "198.51.100.1/32", "port_range": [22, 22]},
            {"action": "drop", "protocol": "icmp"}
        ],
        "outbound": [
            {"action": "reject", "protocol": "udp", "peer_cidr": "192.0.2.0/24", "port_range": [53, 54]}
        ]
    }])).unwrap());
    config
}

fn ok(stdout: &str) -> Result<Output, HostError> {
    Ok(Output {
        success: true,
        stdout: stdout.to_owned(),
        stderr: String::new(),
    })
}

fn absent_table() -> Result<Output, HostError> {
    Err(HostError::Failed {
        program: "nft".into(),
        code: 1,
        stderr: "Error: No such file or directory".into(),
    })
}

#[test]
fn desired_config_installs_then_verifies_and_skips_identical_live_table() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("desired.json");
    std::fs::write(&path, serde_json::to_vec(&config()).unwrap()).unwrap();
    let plane = VpcFirewallPlane {
        inner: FileDataPlane::new(directory.path().to_owned()),
        host: FakeHost::new([absent_table(), ok(""), ok(RULESET), ok(RULESET)]),
    };
    let result = crate::apply_file::run(&path, &plane).unwrap();
    assert!(result.errors.is_empty());
    assert!(result.changed.contains(&SECTION));
    let again = crate::apply_file::run(&path, &plane).unwrap();
    assert!(again.errors.is_empty());
    assert!(again.changed.is_empty());
    let calls = plane.host.calls();
    assert!(calls.iter().all(|call| call.program == "nft"));
    assert_eq!(
        calls
            .iter()
            .map(|call| call.args.as_slice())
            .collect::<Vec<_>>(),
        [LIST, &["-f", "-"], LIST, LIST]
    );
    assert_eq!(
        calls[1].stdin.as_deref(),
        Some(format!("destroy table ip nephos_vpc\n{RULESET}").as_bytes())
    );
}

#[tokio::test]
async fn explicit_empty_replaces_previous_table_with_empty_table() {
    let directory = tempfile::tempdir().unwrap();
    let previous = config();
    let mut config = previous.clone();
    config.version += 1;
    config.vpc_firewalls = Some(vec![]);
    let state = StateDir::new(directory.path());
    state.save_last_config(&previous).unwrap();
    let agent = Agent {
        panel: FakePanel::serving(Some(serde_json::to_vec(&config).unwrap())),
        dataplane: VpcFirewallPlane {
            inner: FileDataPlane::new(state.rendered_dir()),
            host: FakeHost::new([ok(RULESET), ok(""), ok(EMPTY)]),
        },
        host: FakeHost::new([]),
        state,
    };
    assert!(matches!(
        agent.run_once(false).await.unwrap(),
        CycleOutcome::Done { changed, outcome: ApplyOutcome::Applied } if changed.contains(&SECTION)
    ));
    assert_eq!(
        agent.dataplane.host.calls()[1].stdin.as_deref(),
        Some(b"destroy table ip nephos_vpc\ntable ip nephos_vpc {\n}\n".as_slice())
    );
    assert_eq!(
        agent.state.load_last_config().unwrap(),
        Some(config.clone())
    );
    let reports = agent.panel.reports.lock().unwrap();
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].outcome, ApplyOutcome::Applied);
    assert_eq!(reports[0].applied_version, config.version);
}

#[tokio::test]
async fn firewall_snapshot_missing_or_null_is_rejected_without_advancing_revision() {
    let previous = config();
    let next_version = previous.version + 1;
    let mut next = serde_json::to_value(&previous).unwrap();
    next["version"] = next_version.into();
    next.as_object_mut().unwrap().remove("vpc_firewalls");
    let mut null = next.clone();
    null["vpc_firewalls"] = serde_json::Value::Null;

    for (case, body) in [("missing", next), ("null", null)] {
        let directory = tempfile::tempdir().unwrap();
        let state = StateDir::new(directory.path());
        state.save_last_config(&previous).unwrap();
        let agent = Agent {
            panel: FakePanel::serving(Some(serde_json::to_vec(&body).unwrap())),
            dataplane: VpcFirewallPlane {
                inner: FileDataPlane::new(state.rendered_dir()),
                host: FakeHost::new([]),
            },
            host: FakeHost::new([]),
            state,
        };
        assert_eq!(
            agent.run_once(false).await.unwrap(),
            CycleOutcome::Rejected,
            "{case}"
        );
        assert!(agent.dataplane.host.calls().is_empty(), "{case}");
        assert_eq!(
            agent.state.load_last_config().unwrap().as_ref(),
            Some(&previous)
        );
        let reports = agent.panel.reports.lock().unwrap();
        assert_eq!(reports.len(), 1);
        let report = &reports[0];
        assert_eq!(report.outcome, ApplyOutcome::Rejected);
        assert_eq!(report.applied_version, previous.version);
        assert_eq!(report.refused_version, Some(next_version));
        assert_eq!(report.messages[0].section, ConfigSection::Protocol);
        assert!(report.messages[0].message.contains("vpc_firewalls"));
    }
}

#[test]
fn forced_reapply_sends_identical_batch_and_detects_a_missing_rule() {
    let directory = tempfile::tempdir().unwrap();
    let config = config();
    let drifted = RULESET.replace("ip protocol 1 drop", "");
    let plane = VpcFirewallPlane {
        inner: FileDataPlane::new(directory.path().to_owned()),
        host: FakeHost::new([ok(""), ok(RULESET), ok(""), ok(&drifted)]),
    };
    plane.apply(SECTION, RULESET, &config).unwrap();
    assert!(matches!(
        plane.apply(SECTION, RULESET, &config),
        Err(DataPlaneError::FirewallReadBack)
    ));
    let calls = plane.host.calls();
    assert_eq!(calls[0], calls[2]);
    assert_eq!(calls[1], calls[3]);
}

#[test]
fn malformed_config_is_refused_before_nft_and_legacy_omission_is_inert() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("desired.json");
    let plane = VpcFirewallPlane {
        inner: FileDataPlane::new(directory.path().to_owned()),
        host: FakeHost::new([]),
    };
    let mut config = config();
    config.vpc_firewalls.as_mut().unwrap()[0].inbound[0].port_range = Some((0, 22));
    std::fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();
    assert!(crate::apply_file::run(&path, &plane).is_err());
    assert!(plane.current(SECTION, &config).is_err());
    assert!(plane.apply(SECTION, RULESET, &config).is_err());

    let legacy = empty_config();
    assert_eq!(
        plane.current(SECTION, &legacy).unwrap().as_deref(),
        Some("")
    );
    assert!(plane.host.calls().is_empty());
}

#[test]
fn sorting_topology_keeps_each_direction_in_storage_order() {
    let mut config = config();
    let vpcs = config.vpc_firewalls.as_mut().unwrap();
    let mut second = vpcs[0].clone();
    second.vpc_id = "01936f8a-0000-7000-8000-000000000004".parse().unwrap();
    second.subnets = vec!["172.16.6.0".parse().unwrap(), "172.16.5.0".parse().unwrap()];
    second.interfaces = vec!["vrf_nx000004".into(), "nx000005".into()];
    vpcs.push(second);
    let wanted = render(&config).unwrap();
    let vpcs = config.vpc_firewalls.as_mut().unwrap();
    vpcs.reverse();
    vpcs[0].subnets.reverse();
    vpcs[0].interfaces.reverse();
    assert_eq!(render(&config).unwrap(), wanted);
    config.vpc_firewalls.as_mut().unwrap()[1].inbound.reverse();
    assert_ne!(render(&config).unwrap(), wanted);
}

#[test]
fn every_in_chain_sends_guest_firewall_bridges_to_inside_before_drop() {
    let mut config = config();
    let vpcs = config.vpc_firewalls.as_mut().unwrap();
    let mut second = vpcs[0].clone();
    second.vpc_id = "01936f8a-0000-7000-8000-000000000004".parse().unwrap();
    second.subnets = vec!["172.16.5.0".parse().unwrap()];
    second.interfaces = vec!["vrf_nx000004".into()];
    vpcs.push(second);
    let table = render(&config).unwrap();
    for id in [
        "01936f8a000070008000000000000003",
        "01936f8a000070008000000000000004",
    ] {
        let start = table.find(&format!("chain vpc_{id}_in {{")).unwrap();
        let chain = &table[start..][..table[start..].find("    }\n").unwrap()];
        let lines: Vec<_> = chain.lines().map(str::trim).collect();
        let jump = format!("iifname \"fwbr*\" goto vpc_{id}_inside");
        let at = lines.iter().position(|line| *line == jump).unwrap();
        assert_eq!(lines[at + 1], "drop");
        assert!(
            lines[..at]
                .iter()
                .any(|line| line.starts_with("iifname \"vrf_"))
        );
    }
}

#[test]
fn changed_rule_replaces_the_complete_live_table() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("desired.json");
    let mut config = config();
    config.version += 1;
    config.vpc_firewalls.as_mut().unwrap()[0].inbound.remove(0);
    let replaced = RULESET.replace("        ip saddr 198.51.100.1 tcp dport 22 accept\n", "");
    let plane = VpcFirewallPlane {
        inner: FileDataPlane::new(directory.path().to_owned()),
        host: FakeHost::new([ok(RULESET), ok(""), ok(&replaced), ok(&replaced)]),
    };
    std::fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();
    let result = crate::apply_file::run(&path, &plane).unwrap();
    assert!(result.errors.is_empty());
    assert!(result.changed.contains(&SECTION));
    let again = crate::apply_file::run(&path, &plane).unwrap();
    assert!(again.errors.is_empty());
    assert!(again.changed.is_empty());
    let writes: Vec<_> = plane
        .host
        .calls()
        .into_iter()
        .filter(|call| call.args == ["-f", "-"])
        .collect();
    assert_eq!(writes.len(), 1);
    assert_eq!(
        writes[0].stdin.as_deref(),
        Some(format!("destroy table ip nephos_vpc\n{replaced}").as_bytes())
    );
}
