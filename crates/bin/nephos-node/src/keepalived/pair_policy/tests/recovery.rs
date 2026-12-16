//! Failure and recovery lifecycle: a failed return lookup, ambiguous topology, observed VIP
//! loss and a lost journal, each checked against the return-policy ownership split.

use super::*;

#[test]
fn a_failed_return_lookup_never_enables_ingress() {
    let lab = Lab::new();
    let config = config();
    // The return policy is installed on every exit node, so the failing
    // lookup is hit by the first apply on the backup too: it reports the
    // failure and leaves no ingress path behind.
    lab.host.0.lock().unwrap().fail_return = true;
    assert!(
        lab.plane()
            .apply(SECTION, &render(&config, SECTION).unwrap(), &config)
            .is_err()
    );
    assert!(lab.operations().iter().all(|op| !op.contains("pref 80")));
    lab.hold_vips(&["10.10.40.101"]);
    assert!(lab.event("pool-a", "MASTER").is_err());
    assert!(
        lab.operations()
            .iter()
            .all(|op| !op.starts_with("rule add pref 800"))
    );
    assert_eq!(lab.host.0.lock().unwrap().routes.len(), 1);

    lab.host.0.lock().unwrap().fail_return = false;
    lab.apply(&config);
    let ops = lab.operations();
    let position = |prefix: &str| ops.iter().position(|op| op.starts_with(prefix));
    let (reply, ingress, hairpin) = (
        position("rule add pref 860 from 172.16.4.11"),
        position("rule add pref 800"),
        position("rule add pref 840"),
    );
    // Ingress opens only after the return path is live, and the hairpin last.
    assert!(reply.is_some() && reply < ingress && ingress < hairpin);
    // The backup's pair (pool-b) gets its return policy but no entry path.
    assert!(
        ops.iter()
            .all(|op| !op.contains("172.16.4.12") || op.contains("pref 860"))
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
    // Pair b is not owned here but still carries its return policy, so the
    // shared return table survives: only pair a's rules are withdrawn, entry
    // paths first, the reply rule last.
    let prefixes: Vec<_> = ops
        .iter()
        .map(|op| op.split_whitespace().take(4).collect::<Vec<_>>().join(" "))
        .collect();
    assert_eq!(
        prefixes,
        [
            "rule del pref 800",
            "rule del pref 840",
            "rule del pref 801",
            "rule del pref 860"
        ]
    );
    assert!(ops.iter().all(|op| op.contains("172.16.4.11")));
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
    // The journal is rebuilt from the live ingress rules, so the lost VIP is
    // still recognised: both pairs close their entry paths (800, 840, 801) and
    // keep the shared return policy that the backup carries.
    let ops = lab.operations();
    assert_eq!(ops.len(), 6);
    assert!(ops[0].starts_with("rule del pref 800"));
    assert!(ops.iter().all(|op| op.contains(" del ")));
    let kernel = lab.host.0.lock().unwrap();
    let ours = |row: &&Value| row["protocol"] == "242";
    let mut priorities: Vec<_> = kernel
        .rules
        .iter()
        .filter(ours)
        .map(|row| row["priority"].as_u64().unwrap())
        .collect();
    priorities.sort_unstable();
    assert_eq!(priorities, [860, 860]);
    assert_eq!(kernel.routes.iter().filter(ours).count(), 4);
    assert_eq!(kernel.rules.len(), 5);
    assert_eq!(kernel.routes.len(), 5);
}
