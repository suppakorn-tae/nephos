//! Hairpin reply routing (#947): the pref-845 rules carry a guest's reply back
//! into the source VPC, on the VIP owner only.

use super::*;

/// The fixture's `pref 845` and `pref 846` rules: `ip -j` prints a /24 `dst`
/// with its `dstlen`.
pub(super) fn rule(args: &[&str]) -> Value {
    match args {
        [
            "pref",
            "845",
            "from",
            guest,
            "to",
            subnet,
            "fwmark",
            "0x40000000/0x40000000",
            "lookup",
            table,
            "suppress_prefixlength",
            "0",
            "protocol",
            protocol,
        ] => json!({"priority":845,"src":guest.trim_end_matches("/32"),
            "dst":subnet.trim_end_matches("/24"),"dstlen":24,"fwmark":"0x40000000",
            "fwmask":"0x40000000","table":table,"suppress_prefixlen":0,"protocol":protocol}),
        [
            "pref",
            "846",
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
        ] => json!({"priority":846,"src":"all","iif":dev,"dst":guest.trim_end_matches("/32"),
            "table":table,"suppress_prefixlen":0,"flow_to":realm,"protocol":protocol}),
        _ => panic!("unexpected rule {args:?}"),
    }
}

/// A subnet SNAT rule of the second VPC (`vrf_other`, table 10400).
fn snat(vpc: &str, subnet: &str, vrf: &str) -> NatRule {
    serde_json::from_value(json!({
        "type": "egress_snat",
        "vpc_id": vpc,
        "subnet_id": "01936f8a-0000-7000-8000-0000000000aa",
        "subnet": subnet,
        "vrf_id": 4001,
        "vrf_device": vrf,
        "source_address": "198.51.100.10",
        "egress_interface": "vmbr0.98"
    }))
    .unwrap()
}

const OTHER_VPC: &str = "01936f8a-0000-7000-8000-000000000004";
const GUEST_VPC: &str = "01936f8a-0000-7000-8000-000000000003";

fn config_with_source() -> DesiredHostConfig {
    let mut config = config();
    config
        .nat_rules
        .push(snat(OTHER_VPC, "172.16.6.0", "vrf_other"));
    config
}

fn reply_rows(lab: &Lab) -> Vec<Value> {
    lab.host
        .0
        .lock()
        .unwrap()
        .rules
        .iter()
        .filter(|row| row["priority"] == 845)
        .cloned()
        .collect()
}

fn owner(lab: &Lab, config: &DesiredHostConfig) {
    lab.apply(config);
    lab.hold_vips(&["10.10.40.101"]);
    lab.event("pool-a", "MASTER").unwrap();
}

#[test]
fn the_owner_routes_a_hairpin_reply_into_the_source_vpc_table() {
    let lab = Lab::new();
    owner(&lab, &config_with_source());
    let ops = lab.operations();
    assert!(
        ops.contains(&"rule add pref 845 from 172.16.4.11/32 to 172.16.6.0/24 fwmark 0x40000000/0x40000000 lookup 10400 suppress_prefixlength 0 protocol 242".to_owned()),
        "the spec args: {ops:?}"
    );
    let rows = reply_rows(&lab);
    assert_eq!(rows.len(), 1, "one rule per source subnet");
    let row = &rows[0];
    assert_eq!(row["src"], "172.16.4.11");
    assert_eq!(row["dst"], "172.16.6.0");
    assert_eq!(row["table"], "10400", "the source VPC's own VRF table");
    assert_eq!(row["suppress_prefixlen"], 0, "no default route is followed");
    assert_eq!(row["protocol"], "242");
    let hairpin = ops
        .iter()
        .position(|op| op.starts_with("rule add pref 840"));
    let reply = ops
        .iter()
        .position(|op| op.starts_with("rule add pref 845"));
    assert!(
        hairpin < reply,
        "the reply path opens after the forward one"
    );
}

fn source_rows(lab: &Lab) -> Vec<Value> {
    lab.host
        .0
        .lock()
        .unwrap()
        .rules
        .iter()
        .filter(|row| row["priority"] == 846)
        .cloned()
        .collect()
}

#[test]
fn the_reply_source_check_is_answered_from_the_guests_own_table() {
    let lab = Lab::new();
    owner(&lab, &config_with_source());
    let ops = lab.operations();
    assert!(
        ops.contains(&"rule add pref 846 iif layv to 172.16.4.11/32 lookup 1001 suppress_prefixlength 0 realms 4000 protocol 242".to_owned()),
        "iif is the source VPC's bridge, the table the guest's VRF: {ops:?}"
    );
    let rows = source_rows(&lab);
    assert_eq!(rows.len(), 1, "one rule per source bridge");
    assert_eq!(rows[0]["iif"], "layv");
    assert_eq!(rows[0]["dst"], "172.16.4.11");
    assert_eq!(rows[0]["table"], "1001");
    assert_eq!(
        rows[0]["suppress_prefixlen"], 0,
        "no default route is followed"
    );
    let pref = rows[0]["priority"].as_u64().unwrap();
    assert!(
        840 < pref && pref < 860,
        "behind the forward hairpin rule, ahead of the egress and return rules"
    );
}

#[test]
fn withdrawing_the_reply_path_removes_the_source_check_too() {
    let lab = Lab::new();
    let config = config_with_source();
    owner(&lab, &config);
    lab.operations();
    lab.hold_vips(&[]);
    lab.event("pool-a", "BACKUP").unwrap();
    assert!(source_rows(&lab).is_empty());
    let ops = lab.operations();
    let del = |prefix: &str| ops.iter().position(|op| op.starts_with(prefix));
    assert!(
        del("rule del pref 846") < del("rule del pref 860"),
        "{ops:?}"
    );
}

#[test]
fn journal_loss_keeps_exactly_one_source_check_per_bridge() {
    let lab = Lab::new();
    let config = config_with_source();
    owner(&lab, &config);
    fs::remove_file(lab.dir.path().join("vrrp.nat-pairs.json")).unwrap();
    lab.apply(&config);
    lab.event("pool-a", "MASTER").unwrap();
    assert_eq!(source_rows(&lab).len(), 1);
    assert_eq!(reply_rows(&lab).len(), 1);
}

#[test]
fn the_reply_rule_sits_between_the_forward_hairpin_rule_and_the_return_rule() {
    let lab = Lab::new();
    owner(&lab, &config_with_source());
    let pref = reply_rows(&lab)[0]["priority"].as_u64().unwrap();
    assert!(
        840 < pref && pref < 860,
        "a reply carries the return mark too: the return rule must not see it first"
    );
    assert_eq!(reply_rows(&lab)[0]["fwmark"], "0x40000000");
}

#[test]
fn the_guests_own_vpc_and_a_missing_source_vrf_get_no_reply_rule() {
    let lab = Lab::new();
    let mut config = config_with_source();
    // A subnet of the guest's own VPC, and one whose VRF this host lacks.
    config
        .nat_rules
        .push(snat(GUEST_VPC, "172.16.4.0", "vrf_labz"));
    config
        .nat_rules
        .push(snat(OTHER_VPC, "172.16.7.0", "vrf_absent"));
    owner(&lab, &config);
    let rows = reply_rows(&lab);
    assert_eq!(rows.len(), 1, "only the present source VPC: {rows:?}");
    assert_eq!(rows[0]["dst"], "172.16.6.0");
}

#[test]
fn a_backup_never_opens_the_reply_path() {
    let lab = Lab::new();
    let config = config_with_source();
    lab.apply(&config);
    lab.event("pool-a", "BACKUP").unwrap();
    assert!(reply_rows(&lab).is_empty());
    assert!(
        lab.operations().iter().all(|op| !op.contains("pref 845")),
        "no VIP, no hairpin reply rule"
    );
}

#[test]
fn losing_the_vip_withdraws_the_reply_rule_with_the_other_entry_paths() {
    let lab = Lab::new();
    let config = config_with_source();
    owner(&lab, &config);
    assert_eq!(reply_rows(&lab).len(), 1);
    lab.operations();
    lab.hold_vips(&[]);
    lab.event("pool-a", "BACKUP").unwrap();
    assert!(reply_rows(&lab).is_empty());
    let ops = lab.operations();
    let del = |prefix: &str| ops.iter().position(|op| op.starts_with(prefix));
    assert!(del("rule del pref 845").is_some(), "{ops:?}");
    assert!(
        del("rule del pref 840") < del("rule del pref 860"),
        "entry paths go before the return rule: {ops:?}"
    );
    assert!(
        del("rule del pref 845") < del("rule del pref 860"),
        "{ops:?}"
    );
}

#[test]
fn detaching_the_pair_removes_the_reply_rule() {
    let lab = Lab::new();
    let mut config = config_with_source();
    owner(&lab, &config);
    config.nat_rules.remove(0);
    config.keepalived_instances.remove(0);
    lab.apply(&config);
    assert!(reply_rows(&lab).is_empty(), "no pair, no reply rule");
}

#[test]
fn a_second_apply_and_hook_leave_the_reply_rule_alone() {
    let lab = Lab::new();
    let config = config_with_source();
    owner(&lab, &config);
    lab.operations();
    lab.apply(&config);
    lab.event("pool-a", "MASTER").unwrap();
    assert!(lab.operations().is_empty(), "idempotent");
    assert_eq!(reply_rows(&lab).len(), 1);
}

#[test]
fn a_changed_source_set_replaces_the_reply_rules() {
    let lab = Lab::new();
    let mut config = config_with_source();
    owner(&lab, &config);
    config.nat_rules.pop();
    config
        .nat_rules
        .push(snat(OTHER_VPC, "172.16.8.0", "vrf_other"));
    lab.apply(&config);
    lab.event("pool-a", "MASTER").unwrap();
    let rows = reply_rows(&lab);
    assert_eq!(rows.len(), 1, "the old subnet's rule is gone: {rows:?}");
    assert_eq!(rows[0]["dst"], "172.16.8.0");
}

#[test]
fn a_config_without_other_vpcs_installs_no_reply_rule() {
    let lab = Lab::new();
    owner(&lab, &config());
    assert!(reply_rows(&lab).is_empty());
    assert!(lab.operations().iter().all(|op| !op.contains("pref 845")));
}

#[test]
fn journal_loss_recovers_the_reply_rule_without_a_duplicate() {
    let lab = Lab::new();
    let config = config_with_source();
    owner(&lab, &config);
    lab.operations();
    fs::remove_file(lab.dir.path().join("vrrp.nat-pairs.json")).unwrap();
    lab.apply(&config);
    lab.event("pool-a", "MASTER").unwrap();
    assert_eq!(reply_rows(&lab).len(), 1, "one rule after recovery");
}

#[test]
fn journal_loss_retires_a_stale_reply_rule() {
    let lab = Lab::new();
    let config = config_with_source();
    owner(&lab, &config);
    fs::remove_file(lab.dir.path().join("vrrp.nat-pairs.json")).unwrap();
    {
        let mut kernel = lab.host.0.lock().unwrap();
        // A reply rule for a subnet that is no longer a hairpin source.
        kernel
            .rules
            .iter_mut()
            .filter(|row| row["priority"] == 845)
            .for_each(|row| row["dst"] = json!("172.16.9.0"));
    }
    lab.apply(&config);
    let rows = reply_rows(&lab);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["dst"], "172.16.6.0", "only the wanted subnet");
}
