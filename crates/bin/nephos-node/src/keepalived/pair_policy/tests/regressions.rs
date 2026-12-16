//! Tests policy recovery and failure ordering with a stateful fake kernel.

use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use super::*;
use crate::egress::plane::EgressPlane;

fn journal(lab: &Lab) -> PathBuf {
    lab.dir.path().join("vrrp.nat-pairs.json")
}

fn assert_ingress(lab: &Lab, guest: &str, present: bool) {
    assert_eq!(
        lab.host.0.lock().unwrap().rules.iter().any(|row| {
            row["priority"] == 800 && row["protocol"] == "242" && row["dst"] == guest
        }),
        present,
        "guest {guest}"
    );
}

fn nat_plane(lab: &Lab) -> impl DataPlane {
    lab.wrap(EgressPlane::with_host(
        FileDataPlane::new(lab.dir.path().to_owned()),
        lab.host.clone(),
    ))
}

#[test]
fn rejected_nft_transaction_keeps_previous_pair_policy() {
    let lab = Lab::new();
    lab.hold_vips(&["10.10.40.101", "10.10.40.102"]);
    let plane = nat_plane(&lab);
    let path = lab.dir.path().join("desired.json");
    let mut config = config();
    let second = config.nat_rules.pop().unwrap();
    let second_instance = config.keepalived_instances.pop().unwrap();
    fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();
    let initial = crate::apply_file::run(&path, &plane).unwrap();
    assert!(initial.errors.is_empty());
    assert_ingress(&lab, "172.16.4.11", true);
    let previous = fs::read(journal(&lab)).unwrap();
    let previous_nft = lab.host.0.lock().unwrap().nft.clone();

    config.nat_rules.push(second);
    config.keepalived_instances.push(second_instance);
    fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();
    lab.host.0.lock().unwrap().fail_nft = true;
    lab.operations();
    let rejected = crate::apply_file::run(&path, &plane).unwrap();
    assert_eq!(rejected.errors.len(), 1);
    assert_eq!(rejected.errors[0].0, ConfigSection::NatRules);
    assert!(!rejected.changed.contains(&SECTION));
    assert_eq!(fs::read(journal(&lab)).unwrap(), previous);
    assert_eq!(lab.host.0.lock().unwrap().nft, previous_nft);
    assert!(lab.operations().is_empty());
    assert_ingress(&lab, "172.16.4.11", true);
    assert_ingress(&lab, "172.16.4.12", false);

    lab.host.0.lock().unwrap().fail_nft = false;
    let accepted = crate::apply_file::run(&path, &plane).unwrap();
    assert!(accepted.errors.is_empty());
    assert_ingress(&lab, "172.16.4.12", true);
}

#[test]
fn retired_ingress_is_withdrawn_before_its_guard_is_replaced() {
    let lab = Lab::new();
    let plane = nat_plane(&lab);
    let path = lab.dir.path().join("desired.json");
    let mut config = config();
    lab.hold_vips(&["10.10.40.101", "10.10.40.102"]);
    fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();
    assert!(
        crate::apply_file::run(&path, &plane)
            .unwrap()
            .errors
            .is_empty()
    );

    config.nat_rules.remove(0);
    fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();
    lab.host.0.lock().unwrap().fail_ingress_delete = true;
    lab.operations();
    let failed = crate::apply_file::run(&path, &plane).unwrap();
    assert_eq!(failed.errors[0].0, ConfigSection::NatRules);
    assert!(!lab.operations().contains(&"nft replace".to_owned()));
    assert_ingress(&lab, "172.16.4.11", true);

    lab.host.0.lock().unwrap().fail_ingress_delete = false;
    assert!(
        crate::apply_file::run(&path, &plane)
            .unwrap()
            .errors
            .is_empty()
    );
    let ops = lab.operations();
    let withdraw = ops
        .iter()
        .position(|op| op.starts_with("rule del pref 800"))
        .unwrap();
    let replace = ops.iter().position(|op| op == "nft replace").unwrap();
    assert!(withdraw < replace, "{ops:?}");
    assert_ingress(&lab, "172.16.4.11", false);
    assert_ingress(&lab, "172.16.4.12", true);
}

#[test]
fn rejected_nft_transaction_still_withdraws_a_vip_lost_during_apply() {
    let lab = Lab::new();
    let plane = nat_plane(&lab);
    let path = lab.dir.path().join("desired.json");
    let mut config = config();
    let second = config.nat_rules.pop().unwrap();
    lab.hold_vips(&["10.10.40.101"]);
    fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();
    assert!(
        crate::apply_file::run(&path, &plane)
            .unwrap()
            .errors
            .is_empty()
    );

    config.nat_rules.push(second);
    fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();
    {
        let mut kernel = lab.host.0.lock().unwrap();
        kernel.fail_nft = true;
        kernel.lose_vips_on_nft_failure = true;
    }
    let failed = crate::apply_file::run(&path, &plane).unwrap();
    assert_eq!(failed.errors.len(), 1);
    assert_eq!(failed.errors[0].0, ConfigSection::NatRules);
    assert_ingress(&lab, "172.16.4.11", false);
    let kernel = lab.host.0.lock().unwrap();
    assert!(kernel.rules.iter().all(|row| row["protocol"] != "242"));
    assert!(kernel.routes.iter().all(|row| row["protocol"] != "242"));
    assert_eq!(
        fs::read_to_string(lab.dir.path().join("vrrp/pool-a")).unwrap(),
        "BACKUP"
    );
}

#[test]
fn backup_without_a_journal_preserves_other_masters() {
    for corrupt in [false, true] {
        let lab = Lab::new();
        lab.hold_vips(&["10.10.40.101", "10.10.40.102"]);
        lab.apply(&config());
        if corrupt {
            fs::write(journal(&lab), b"{").unwrap();
        } else {
            fs::remove_file(journal(&lab)).unwrap();
        }
        lab.hold_vips(&["10.10.40.102"]);
        lab.event("pool-a", "BACKUP").unwrap();
        lab.event("pool-a", "BACKUP").unwrap();
        assert_ingress(&lab, "172.16.4.11", false);
        assert_ingress(&lab, "172.16.4.12", true);
        let dir = lab.dir.path().join("vrrp");
        assert_eq!(fs::read_to_string(dir.join("pool-a")).unwrap(), "BACKUP");
        assert_eq!(fs::read_to_string(dir.join("pool-b")).unwrap(), "MASTER");
        let kernel = lab.host.0.lock().unwrap();
        assert!(
            kernel
                .rules
                .iter()
                .any(|row| row["priority"] == 860 && row["src"] == "172.16.4.12")
        );
        assert!(kernel.routes.iter().any(|row| row["protocol"] == "242"));
    }
}

#[test]
fn missing_journal_backup_and_last_pair_removal_use_live_inventory() {
    let lab = Lab::new();
    let mut config = config();
    config.nat_rules.pop();
    config.keepalived_instances.pop();
    lab.hold_vips(&["10.10.40.101"]);
    lab.apply(&config);

    fs::remove_file(journal(&lab)).unwrap();
    lab.hold_vips(&[]);
    lab.event("pool-a", "BACKUP").unwrap();
    assert_ingress(&lab, "172.16.4.11", false);
    assert!(
        lab.operations()
            .iter()
            .any(|op| op.starts_with("rule del pref 800"))
    );

    lab.hold_vips(&["10.10.40.101"]);
    lab.apply(&config);
    assert_ingress(&lab, "172.16.4.11", true);
    fs::remove_file(journal(&lab)).unwrap();
    config.nat_rules.clear();
    config.keepalived_instances.clear();
    lab.apply(&config);
    assert_ingress(&lab, "172.16.4.11", false);
    assert!(lab.plane().current(SECTION, &config).unwrap().is_some());
}

#[test]
fn truncated_journal_recovers_on_apply_and_backup() {
    let lab = Lab::new();
    let config = config();
    lab.hold_vips(&["10.10.40.101"]);
    lab.apply(&config);
    for use_hook in [false, true] {
        lab.hold_vips(&["10.10.40.101"]);
        lab.apply(&config);
        assert_ingress(&lab, "172.16.4.11", true);
        fs::write(journal(&lab), br#"{"installed":["#).unwrap();
        lab.hold_vips(&[]);
        if use_hook {
            lab.event("pool-a", "BACKUP").unwrap();
        } else {
            lab.apply(&config);
        }
        assert_ingress(&lab, "172.16.4.11", false);
    }
}

#[test]
fn rejected_keepalived_reload_still_withdraws_lost_vip() {
    let lab = Lab::new();
    let mut config = config();
    lab.hold_vips(&["10.10.40.101"]);
    lab.apply(&config);
    let path = lab.dir.path().join("keepalived.conf");
    let previous = fs::read(&path).unwrap();

    lab.hold_vips(&[]);
    config.keepalived_instances[0].priority -= 1;
    lab.host.0.lock().unwrap().fail_config_test = true;
    let error = lab
        .plane()
        .apply(SECTION, &render(&config, SECTION).unwrap(), &config)
        .unwrap_err();
    assert!(error.to_string().contains("config test rejected"));
    assert_eq!(fs::read(path).unwrap(), previous);
    assert_ingress(&lab, "172.16.4.11", false);
    // Only the ingress paths close; the backup keeps its return rule.
    assert!(lab.host.0.lock().unwrap().rules.iter().any(|row| {
        row["priority"] == 860 && row["protocol"] == "242" && row["src"] == "172.16.4.11"
    }));
}

#[test]
fn failed_teardown_of_one_pair_does_not_prevent_withdrawing_another() {
    let lab = Lab::new();
    let config = config();
    lab.hold_vips(&["10.10.40.101", "10.10.40.102"]);
    lab.apply(&config);
    lab.hold_vips(&[]);
    lab.host.0.lock().unwrap().fail_delete_guest = Some("172.16.4.11/32");
    let error = lab
        .plane()
        .apply(SECTION, &render(&config, SECTION).unwrap(), &config)
        .unwrap_err();
    assert!(error.to_string().contains("prohibit delete failed"));
    assert_ingress(&lab, "172.16.4.11", false);
    assert_ingress(&lab, "172.16.4.12", false);
    assert_eq!(
        fs::read_to_string(lab.dir.path().join("vrrp/pool-b")).unwrap(),
        "BACKUP"
    );

    lab.host.0.lock().unwrap().fail_delete_guest = None;
    lab.apply(&config);
    // The return policy (860) stays on the non-owner; only the ingress entry
    // paths are withdrawn.
    assert!(
        lab.host
            .0
            .lock()
            .unwrap()
            .rules
            .iter()
            .all(|row| row["protocol"] != "242" || row["priority"] == 860)
    );
}

#[test]
fn failed_route_inventory_still_withdraws_ingress_and_reports_vip_loss() {
    let lab = Lab::new();
    let config = config();
    lab.hold_vips(&["10.10.40.101"]);
    lab.apply(&config);
    lab.hold_vips(&[]);
    lab.host.0.lock().unwrap().fail_route_inventory = true;
    let error = lab
        .plane()
        .apply(SECTION, &render(&config, SECTION).unwrap(), &config)
        .unwrap_err();
    assert!(error.to_string().contains("route inventory failed"));
    assert_ingress(&lab, "172.16.4.11", false);
    assert_eq!(
        fs::read_to_string(lab.dir.path().join("vrrp/pool-a")).unwrap(),
        "BACKUP"
    );
}

#[test]
fn removing_an_instance_clears_master_even_after_a_queued_hook() {
    let lab = Lab::new();
    let mut config = config();
    lab.hold_vips(&["10.10.40.101", "10.10.40.102"]);
    lab.apply(&config);
    let dir = lab.dir.path().join("vrrp");
    assert_eq!(fs::read_to_string(dir.join("pool-a")).unwrap(), "MASTER");

    config.nat_rules.remove(0);
    config.keepalived_instances.remove(0);
    lab.apply(&config);
    lab.event("pool-a", "MASTER").unwrap();
    assert!(!dir.join("pool-a").exists());
    assert_eq!(fs::read_to_string(dir.join("pool-b")).unwrap(), "MASTER");
}

#[test]
fn return_allocation_skips_a_vrf_created_after_the_first_inventory() {
    let lab = Lab::new();
    let config = config();
    // The return table is allocated on every exit node, VIP held or not, so the
    // first apply on the backup already meets the late VRF.
    lab.host.0.lock().unwrap().late_vrf = true;
    lab.apply(&config);
    let operations = lab.operations();
    assert!(operations.iter().any(|op| op.contains("lookup 10402")));
    assert!(!operations.iter().any(|op| op.contains("10401")));
    lab.hold_vips(&["10.10.40.101"]);
    lab.event("pool-a", "MASTER").unwrap();
    let operations = lab.operations();
    assert!(operations.iter().any(|op| op.contains("pref 800")));
    assert!(!operations.iter().any(|op| op.contains("10401")));
}

#[test]
fn pair_lock_is_private_on_creation_and_upgrade() {
    let lab = Lab::new();
    let state_dir = lab.dir.path().join("vrrp");
    let runtime = Runtime::new(&state_dir);
    let path = lab.dir.path().join("vrrp.nat-pairs.lock");
    drop(runtime.lock().unwrap());
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    drop(runtime.lock().unwrap());
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
}

#[test]
fn detached_pair_stays_withdrawn_when_a_journalless_apply_fails() {
    for corrupt in [false, true] {
        let lab = Lab::new();
        let plane = nat_plane(&lab);
        let path = lab.dir.path().join("desired.json");
        lab.hold_vips(&["10.10.40.101", "10.10.40.102"]);
        fs::write(&path, serde_json::to_vec(&config()).unwrap()).unwrap();
        assert!(
            crate::apply_file::run(&path, &plane)
                .unwrap()
                .errors
                .is_empty()
        );
        assert_ingress(&lab, "172.16.4.11", true);
        // The journal is lost, so the topology file is the recovery
        // authorization the next hook reads.
        if corrupt {
            fs::write(journal(&lab), br#"{"installed":["#).unwrap();
        } else {
            fs::remove_file(journal(&lab)).unwrap();
        }
        // Detach the first pair while its VIP is still held, and change the
        // keepalived instances so the Keepalived section must run its config
        // test after the NAT guard is replaced.
        let mut config = config();
        config.nat_rules.remove(0);
        config.keepalived_instances[0].priority -= 1;
        fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();
        lab.host.0.lock().unwrap().fail_config_test = true;
        lab.operations();
        let failed = crate::apply_file::run(&path, &plane).unwrap();
        assert_eq!(failed.errors.len(), 1);
        assert_eq!(failed.errors[0].0, ConfigSection::Keepalived);
        assert!(
            failed.errors[0]
                .1
                .to_string()
                .contains("config test rejected")
        );
        assert!(failed.changed.contains(&ConfigSection::NatRules));
        let ops = lab.operations();
        let withdraw = ops
            .iter()
            .position(|op| op.starts_with("rule del pref 800"))
            .unwrap();
        let replace = ops.iter().position(|op| op == "nft replace").unwrap();
        assert!(withdraw < replace, "{ops:?}");
        assert_ingress(&lab, "172.16.4.11", false);
        assert_ingress(&lab, "172.16.4.12", true);
        // A later MASTER hook must not resurrect the detached pair from the
        // old authorization: the nftables guard is gone, so reinstalling the
        // ingress would route traffic into the VRF unguarded.
        lab.operations();
        lab.event("pool-a", "MASTER").unwrap();
        assert!(lab.operations().is_empty(), "the hook stays a no-op");
        assert_ingress(&lab, "172.16.4.11", false);
        assert_ingress(&lab, "172.16.4.12", true);
        assert_eq!(
            fs::read_to_string(lab.dir.path().join("vrrp").join("pool-a")).unwrap(),
            "MASTER"
        );
        // Re-running the failed cycle and the hook changes nothing.
        let retry = crate::apply_file::run(&path, &plane).unwrap();
        assert_eq!(retry.errors.len(), 1);
        assert!(
            retry.errors[0]
                .1
                .to_string()
                .contains("config test rejected")
        );
        lab.operations();
        lab.event("pool-a", "MASTER").unwrap();
        let ops = lab.operations();
        assert!(ops.is_empty(), "the retry hook mutated routing: {ops:?}");
        assert_ingress(&lab, "172.16.4.11", false);
        assert_ingress(&lab, "172.16.4.12", true);
    }
}
