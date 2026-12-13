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

#[test]
fn rejected_nft_transaction_keeps_previous_pair_policy() {
    let lab = Lab::new();
    lab.hold_vips(&["10.10.40.101", "10.10.40.102"]);
    let plane = EgressPlane::with_host(lab.plane(), lab.host.clone());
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
    assert!(
        lab.host
            .0
            .lock()
            .unwrap()
            .rules
            .iter()
            .all(|row| row["protocol"] != "242")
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
    lab.apply(&config);
    lab.hold_vips(&["10.10.40.101"]);
    lab.host.0.lock().unwrap().late_vrf = true;
    lab.event("pool-a", "MASTER").unwrap();
    let operations = lab.operations();
    assert!(operations.iter().any(|op| op.contains("lookup 10402")));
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
