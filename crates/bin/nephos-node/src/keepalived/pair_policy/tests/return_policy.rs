//! Return-policy ownership (#947): the pref-860 reply rule and its managed
//! return table install on both exit nodes; the ingress, prohibit and hairpin
//! entry paths stay VIP-owner-only.

use super::*;

#[test]
fn a_non_vip_node_installs_only_the_return_policy() {
    let lab = Lab::new();
    // The host holds no VIP, so it is the guest's node rather than the owner.
    lab.apply(&config());
    let ops = lab.operations();
    assert!(
        ops.iter().any(|op| op.starts_with("rule add pref 860")),
        "the non-owner installs the return rule: {ops:?}"
    );
    assert!(
        ops.iter().any(|op| op.contains("table 10401")),
        "the non-owner installs the return table routes: {ops:?}"
    );
    assert!(
        !ops.iter().any(|op| op.contains("pref 800")),
        "the non-owner keeps ingress closed: {ops:?}"
    );
    assert!(
        !ops.iter().any(|op| op.contains("pref 801")),
        "the non-owner keeps prohibit closed: {ops:?}"
    );
    assert!(
        !ops.iter().any(|op| op.contains("pref 840")),
        "the non-owner keeps hairpin closed: {ops:?}"
    );
}

#[test]
fn a_vip_owner_installs_the_full_policy() {
    let lab = Lab::new();
    lab.apply(&config());
    lab.hold_vips(&["10.10.40.101"]);
    lab.event("pool-a", "MASTER").unwrap();
    // The owner ends up with every rule of the pair live. The return rule was
    // already present from the shared return policy; holding the VIP adds the
    // ingress, prohibit and hairpin entry paths on top of it.
    let rules = lab.host.0.lock().unwrap().rules.clone();
    for pref in [860, 801, 800, 840] {
        assert!(
            rules.iter().any(|row| row["priority"] == pref && row["protocol"] == "242"),
            "the VIP owner holds the pref-{pref} rule live: {rules:?}"
        );
    }
    let routes = lab.host.0.lock().unwrap().routes.clone();
    assert!(
        routes
            .iter()
            .any(|row| row["table"] == "10401" && row["protocol"] == "242"),
        "the VIP owner holds the return table routes live: {routes:?}"
    );
}

#[test]
fn teardown_removes_both_the_return_and_the_ingress_policy() {
    let lab = Lab::new();
    lab.apply(&config());
    lab.hold_vips(&["10.10.40.101"]);
    lab.event("pool-a", "MASTER").unwrap();
    lab.operations();
    let mut config = config();
    config.nat_rules.clear();
    lab.apply(&config);
    let ops = lab.operations();
    assert!(
        ops.iter().any(|op| op.starts_with("rule del pref 860")),
        "teardown withdraws the return rule: {ops:?}"
    );
    assert!(
        ops.iter().any(|op| op.starts_with("rule del pref 800")),
        "teardown withdraws the ingress rule: {ops:?}"
    );
    assert!(
        ops.iter().any(|op| op.starts_with("rule del pref 840")),
        "teardown withdraws the hairpin rule: {ops:?}"
    );
}

#[test]
fn no_pair_installs_nothing() {
    let lab = Lab::new();
    let mut config = config();
    config.nat_rules.clear();
    lab.apply(&config);
    let ops = lab.operations();
    assert!(ops.is_empty(), "no pair installs nothing: {ops:?}");
}