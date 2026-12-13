//! #490's gateway-ARP exemption tests: the exemption block's content — dynamic
//! gateway discovery, dynamic VRF-table read, skip-with-log, idempotent
//! del-then-add, loud failure on a missing table — its ordering against the
//! policy rule, and its tracking of a renamed VRF device. A sibling module
//! because `tests.rs` sits at the 800-line test-file cap.

use nephos_proto::{DesiredHostConfig, EgressSnat, KeepalivedInstance, NatRule, VrfEgressRoute};

use super::{notify, policy};
use crate::dataplane::testutil::empty_config;

/// The reference's proven values (docs/egress-reference.md), as in `tests.rs`:
/// the egress VLAN device, VRID 98, the shared egress address.
fn instance(name: &str, priority: u8) -> KeepalivedInstance {
    KeepalivedInstance {
        name: name.to_owned(),
        virtual_router_id: 98,
        priority,
        interface: "vmbr1.98".to_owned(),
        virtual_addresses: vec!["198.51.100.10".parse().expect("fixture address")],
    }
}

/// One egress VPC (172.16.4.0/24 in `vrf_labz`, proto table 1001) with its
/// SDN egress route — the same fixture `tests.rs` renders.
fn egress_config() -> DesiredHostConfig {
    let mut config = empty_config();
    let vpc_id = "01936f8a-0000-7000-8000-000000000001"
        .parse()
        .expect("fixture UUID");
    config.nat_rules = vec![NatRule::EgressSnat(EgressSnat {
        vpc_id,
        subnet_id: "01936f8a-0000-7000-8000-000000000002"
            .parse()
            .expect("fixture UUID"),
        subnet: "172.16.4.0".parse().expect("fixture address"),
        vrf_id: 1001,
        vrf_device: "vrf_labz".to_owned(),
        source_address: "198.51.100.10".parse().expect("fixture address"),
        egress_interface: "vmbr1.98".to_owned(),
    })];
    config.vrf_routes = vec![VrfEgressRoute {
        vpc_id,
        vrf_id: 1001,
        default_via: "198.51.100.1".parse().expect("fixture address"),
        source_address: "198.51.100.11".parse().expect("fixture address"),
        egress_interface: "vmbr1.98".to_owned(),
        mtu: 1450,
    }];
    config
}

fn egress_policy() -> policy::EgressPolicy {
    policy::derive(&egress_config())
}

fn master_script() -> notify::NotifyScript {
    notify::render_scripts(&[instance("nephos-egress", 150)], &egress_policy())
        .into_iter()
        .find(|script| script.file_name == "nephos-egress-master.sh")
        .expect("the master script")
}

fn backup_script() -> notify::NotifyScript {
    notify::render_scripts(&[instance("nephos-egress", 150)], &egress_policy())
        .into_iter()
        .find(|script| script.file_name == "nephos-egress-backup.sh")
        .expect("the backup script")
}

/// #490 ordering: the exemption (850) goes in **before** rule 900 on the
/// master — 850-without-900 is harmless, but 900-without-850 is the ARP gap
/// #490 closes — and the backup re-asserts it **before** tearing 900 and
/// table 98 down, so a promotion never runs without the exemption.
#[test]
fn the_exemption_is_installed_before_the_policy_rule_and_reasserted_on_backup() {
    let master = master_script();
    let exempt_add = master
        .content
        .find("ip rule add pref 850")
        .expect("the master script must install the exemption");
    let policy_add = master
        .content
        .find("ip rule add pref 900")
        .expect("the master script must install the policy rule");
    assert!(
        exempt_add < policy_add,
        "rule 850 must precede rule 900: {}",
        master.content
    );
    let backup = backup_script();
    let backup_exempt = backup
        .content
        .find("ip rule add pref 850")
        .expect("the backup script must re-assert the exemption");
    let backup_del = backup
        .content
        .find("ip -4 rule flush pref 900 lookup 98 protocol 0")
        .expect("the backup script must tear the policy rule down");
    let backup_flush = backup
        .content
        .find("ip route flush table 98")
        .expect("the backup script must flush table 98");
    assert!(
        backup_exempt < backup_del && backup_del < backup_flush,
        "the backup must re-assert the exemption, then tear 900 down, then flush: {}",
        backup.content
    );
}

/// #490: the exemption discovers the gateway at election time — the node's
/// own address inside the configured VPC subnet — and reads the VRF's routing
/// table dynamically, so neither the gateway address (`.1` would be a magic
/// constant the architecture does not promise per-host) nor the table number
/// (the VRF's, not the proto's `vrf_id`) is baked in. A node with no address
/// in the subnet skips with a log line instead of failing the script.
#[test]
fn the_exemption_discovers_the_gateway_and_reads_the_table_dynamically() {
    let master = master_script();
    assert!(
        master
            .content
            .contains("ip -4 -o addr show to 172.16.4.0/24"),
        "the gateway must be discovered from the node's own addresses: {}",
        master.content
    );
    assert!(
        master.content.contains("ip vrf show vrf_labz")
            && master.content.contains(r#"lookup "$t""#),
        "the VRF table must be read dynamically: {}",
        master.content
    );
    assert!(
        master
            .content
            .contains("gateway ARP exemption skipped: no local address in 172.16.4.0/24"),
        "a node with no address in the subnet must log and skip: {}",
        master.content
    );
    assert!(
        !master.content.contains("lookup 1001") && !master.content.contains("172.16.4.1"),
        "neither the proto vrf_id nor a baked `.1` gateway may appear: {}",
        master.content
    );
}

/// #490: the table read follows the configured VRF device — if the device is
/// renamed, the exemption reads the new one's table, never a stale number.
#[test]
fn the_exemption_table_read_follows_the_configured_vrf_device() {
    let mut config = egress_config();
    let NatRule::EgressSnat(snat) = &mut config.nat_rules[0] else {
        panic!("the fixture's first NAT rule is the egress SNAT");
    };
    snat.vrf_device = "vrf_renamed".to_owned();
    let master =
        notify::render_scripts(&[instance("nephos-egress", 150)], &policy::derive(&config))
            .into_iter()
            .find(|script| script.file_name == "nephos-egress-master.sh")
            .expect("the master script");
    assert!(
        master.content.contains("ip vrf show vrf_renamed"),
        "the exemption must read the table from the configured device: {}",
        master.content
    );
    assert!(
        !master.content.contains("vrf_labz"),
        "the old device name must not survive a rename: {}",
        master.content
    );
}

/// #490: the exemption is idempotent — a best-effort delete of any previous
/// rule precedes the add — and fails loudly when the VRF has no routing
/// table, before the policy rule goes in (the safe BGP-steering fallback).
#[test]
fn the_exemption_is_idempotent_and_fails_loudly_on_a_missing_table() {
    let master = master_script();
    let del = master
        .content
        .find("ip rule del pref 850 2>/dev/null || true")
        .expect("the best-effort delete of a previous rule");
    let add = master
        .content
        .find(r#"ip rule add pref 850 to "$gw" lookup "$t" || exit 1"#)
        .expect("the exemption add");
    assert!(
        del < add,
        "the delete must precede the add: {}",
        master.content
    );
    assert!(
        master.content.contains(r#"case "$t" in ''|*[!0-9]*)"#),
        "the table id must be validated numerically: {}",
        master.content
    );
    assert!(
        master
            .content
            .contains(r#"echo "ERROR: no routing table for vrf_labz" >&2; exit 1"#),
        "an unreadable table must fail the script loudly: {}",
        master.content
    );
}
