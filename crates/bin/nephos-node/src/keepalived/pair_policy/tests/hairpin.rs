//! Hairpin routing policy (#934): the pref-840 rule every managed pair owns.

use super::*;

fn hairpin_rows(lab: &Lab) -> Vec<Value> {
    lab.host
        .0
        .lock()
        .unwrap()
        .rules
        .iter()
        .filter(|row| row["priority"] == 840)
        .cloned()
        .collect()
}

#[test]
fn every_pair_installs_exactly_one_hairpin_rule_with_the_spec_args() {
    let lab = Lab::new();
    lab.apply(&config());
    lab.hold_vips(&["10.10.40.101", "10.10.40.102"]);
    lab.event("pool-a", "MASTER").unwrap();
    lab.event("pool-b", "MASTER").unwrap();
    let ops = lab.operations();
    for guest in ["172.16.4.11", "172.16.4.12"] {
        assert!(
            ops.contains(&format!(
                "rule add pref 840 fwmark 0x40000000/0x40000000 to {guest}/32 lookup 1001 suppress_prefixlength 0 realms 4000 protocol 242"
            )),
            "the spec args for {guest}: {ops:?}"
        );
    }
    assert_eq!(
        ops.iter()
            .filter(|op| op.starts_with("rule add pref 840"))
            .count(),
        2,
        "one hairpin rule per pair"
    );
    let rows = hairpin_rows(&lab);
    assert_eq!(rows.len(), 2, "one live hairpin rule per pair");
    let mut guests: Vec<_> = rows
        .iter()
        .map(|row| row["dst"].as_str().unwrap())
        .collect();
    guests.sort_unstable();
    assert_eq!(guests, ["172.16.4.11", "172.16.4.12"]);
    for row in &rows {
        assert_eq!(row["protocol"], "242");
        assert_eq!(row["src"], "all");
        assert_eq!(row["table"], "1001");
        assert_eq!(row["flow_to"], "4000");
        assert_eq!(row["suppress_prefixlen"], 0);
    }
}

#[test]
fn the_hairpin_preference_stays_below_the_return_rule_and_matches_only_its_mark() {
    let lab = Lab::new();
    lab.apply(&config());
    lab.hold_vips(&["10.10.40.101"]);
    lab.event("pool-a", "MASTER").unwrap();
    let rows = hairpin_rows(&lab);
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    let pref = row["priority"].as_u64().unwrap();
    assert_eq!(pref, 840, "the hairpin preference is pinned");
    assert!(
        pref < 860,
        "a paired guest's hairpin packet also carries the return mark, \
         so the hairpin rule must be evaluated before the return rule"
    );
    assert_eq!(row["fwmark"], "0x40000000");
    assert_eq!(row["fwmask"], "0x40000000");
}

#[test]
fn a_second_apply_and_hook_leave_the_hairpin_rule_in_place() {
    let lab = Lab::new();
    let config = config();
    lab.apply(&config);
    lab.hold_vips(&["10.10.40.101"]);
    lab.event("pool-a", "MASTER").unwrap();
    assert_eq!(hairpin_rows(&lab).len(), 1);
    lab.operations();
    lab.apply(&config);
    lab.event("pool-a", "MASTER").unwrap();
    assert!(
        lab.operations().is_empty(),
        "a second apply and a repeated hook are no-ops"
    );
    assert_eq!(hairpin_rows(&lab).len(), 1);
}

#[test]
fn detaching_a_pair_removes_its_hairpin_rule_and_keeps_the_others() {
    let lab = Lab::new();
    let mut config = config();
    lab.apply(&config);
    lab.hold_vips(&["10.10.40.101", "10.10.40.102"]);
    lab.event("pool-a", "MASTER").unwrap();
    lab.event("pool-b", "MASTER").unwrap();
    lab.operations();
    assert_eq!(hairpin_rows(&lab).len(), 2);

    config.nat_rules.remove(0);
    config.keepalived_instances.remove(0);
    lab.apply(&config);
    let rows = hairpin_rows(&lab);
    assert_eq!(rows.len(), 1, "the detached pair's hairpin rule is gone");
    assert_eq!(rows[0]["dst"], "172.16.4.12");
    lab.operations();
    lab.apply(&config);
    assert!(lab.operations().is_empty());
    assert_eq!(hairpin_rows(&lab).len(), 1);
}

#[test]
fn recovery_retires_a_stale_hairpin_rule_before_reinstalling_the_pair() {
    let lab = Lab::new();
    let config = config();
    lab.hold_vips(&["10.10.40.101"]);
    lab.apply(&config);
    lab.operations();
    fs::remove_file(lab.dir.path().join("vrrp.nat-pairs.json")).unwrap();
    {
        let mut kernel = lab.host.0.lock().unwrap();
        // A hairpin row the recovered pair no longer owns.
        kernel
            .rules
            .iter_mut()
            .filter(|row| row["priority"] == 840)
            .for_each(|row| row["table"] = json!("10405"));
    }
    lab.apply(&config);
    let ops = lab.operations();
    assert!(
        ops.first()
            .is_some_and(|op| op.starts_with("rule del pref 840")),
        "the stale hairpin rule is retired first: {ops:?}"
    );
    let rows = hairpin_rows(&lab);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["table"], "1001", "the pair's own rule is back");
}

#[test]
fn a_config_without_pairs_installs_no_hairpin_rule() {
    let lab = Lab::new();
    let mut config = config();
    config.nat_rules.clear();
    config.keepalived_instances.clear();
    lab.apply(&config);
    lab.hold_vips(&["10.10.40.101"]);
    lab.event("pool-a", "MASTER").unwrap();
    lab.apply(&config);
    let ops = lab.operations();
    assert!(
        ops.iter().all(|op| !op.contains("pref 840")),
        "no pair, no hairpin rule: {ops:?}"
    );
    assert!(
        lab.host
            .0
            .lock()
            .unwrap()
            .rules
            .iter()
            .all(|row| row["protocol"] != "242"),
        "the pair-less policy stays byte-identical"
    );
}
