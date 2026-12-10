//! Golden tests for the keepalived plane: the exact conf text and the exact
//! host commands, against a fake host and a temp dir (nothing on the machine
//! is touched).

use std::fs;
use std::path::{Path, PathBuf};

use nephos_proto::{
    ConfigSection, DesiredHostConfig, EgressSnat, KeepalivedInstance, NatRule, VrfEgressRoute,
};

use super::{KeepalivedPlane, policy, render_conf};
use crate::dataplane::{DataPlane, DataPlaneError, FileDataPlane, testutil::empty_config};
use crate::host::{FakeHost, HostCall, HostError, Output};

/// The reference's proven values (docs/egress-reference.md): the egress VLAN
/// device, VRID 98, the shared egress address, node-1's higher priority. All
/// are example values already committed in that document.
fn instance(name: &str, priority: u8) -> KeepalivedInstance {
    KeepalivedInstance {
        name: name.to_owned(),
        virtual_router_id: 98,
        priority,
        interface: "vmbr1.98".to_owned(),
        virtual_addresses: vec!["198.51.100.10".parse().expect("fixture address")],
    }
}

fn stored(instances: &[KeepalivedInstance]) -> String {
    serde_json::to_string_pretty(instances).unwrap()
}

fn ok(stdout: &str) -> Output {
    Output {
        success: true,
        stdout: stdout.to_owned(),
        stderr: String::new(),
    }
}

fn call(program: &str, args: &[&str]) -> HostCall {
    HostCall {
        program: program.to_owned(),
        args: args.iter().map(|arg| (*arg).to_owned()).collect(),
        stdin: None,
    }
}

/// A plane over a temp-dir data plane that already holds `stored`, with
/// `responses` queued for the host commands. The `TempDir` must outlive the
/// plane; the caller keeps it. The conf and state paths live inside the temp
/// dir, so nothing is written outside it.
fn ka_plane(
    stored: &str,
    responses: impl IntoIterator<Item = Result<Output, HostError>>,
) -> (KeepalivedPlane<FileDataPlane, FakeHost>, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let inner = FileDataPlane::new(dir.path().to_owned());
    inner
        .apply(ConfigSection::Keepalived, stored, &empty_config())
        .unwrap();
    let plane = KeepalivedPlane::with_host(
        inner,
        FakeHost::new(responses),
        dir.path().join("keepalived.conf"),
        dir.path().join("run/vrrp"),
    );
    (plane, dir)
}

/// The temp file the plane writes the conf to before checking it: next to the
/// conf, a dot-file.
fn tmp_path(dir: &Path) -> PathBuf {
    dir.join(".keepalived.conf.tmp")
}

fn config_test_call(dir: &Path) -> HostCall {
    call(
        "keepalived",
        &["--config-test", "-f", tmp_path(dir).to_str().unwrap()],
    )
}

/// The user check the plane runs before `--config-test` (#484).
fn getent_call() -> HostCall {
    call("getent", &["passwd", "keepalived_script"])
}

/// The creation the plane runs when the check says the user is missing.
fn useradd_call() -> HostCall {
    call(
        "useradd",
        &["--system", "--no-create-home", "keepalived_script"],
    )
}

/// The host response for a `keepalived_script` user that already exists.
fn user_exists() -> Result<Output, HostError> {
    Ok(ok(
        "keepalived_script:x:112:119::/nonexistent:/usr/sbin/nologin\n",
    ))
}

/// The host response for a missing user: `getent` exits 2 when it finds no
/// line.
fn user_missing() -> Result<Output, HostError> {
    Err(HostError::Failed {
        program: "getent".to_owned(),
        code: 2,
        stderr: String::new(),
    })
}

/// A config with one egress VPC — the lab's shape
/// (`ci/lab/fixtures/node-1.json`, example values): the SNAT rule names the
/// VPC subnet and its VRF device, the VRF route the gateway, the egress
/// interface and the node-local source whose /24 is the egress VLAN's
/// connected network.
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

/// The policy for a config with no egress sections: the notify scripts only
/// tear down — the safe default for a host that never had egress (#486).
fn no_policy() -> policy::EgressPolicy {
    policy::derive(&empty_config())
}

/// The policy derived from [`egress_config`].
fn egress_policy() -> policy::EgressPolicy {
    policy::derive(&egress_config())
}

/// The reference's conf for node-1: priority 150, `state BACKUP`, VRID 98, the
/// shared address on the egress VLAN, `advert_int 1`, and `notify` writing
/// MASTER/BACKUP/FAULT into the state dir — plus the `global_defs` block that
/// enables script security, without which `keepalived --config-test` exits 6
/// (SECURITY VIOLATION) on a conf with notify scripts (#445). Node-2 differs
/// only in priority.
///
/// Two additions over the lab reference, forced by the agent's own gate: every
/// `notify` line names `root` as its user (with script security on, a line
/// without a user token runs as `keepalived_script`, which can write neither
/// the root-owned state dir nor an `ip` command), and the MASTER/BACKUP
/// scripts carry the egress policy route (#486) — derived from no egress
/// sections here, so they only tear the policy down. The policy's own goldens
/// are below.
#[test]
fn conf_matches_the_reference() {
    let node_1 = r#"# Managed by nephos-node. Do not edit: rebuilt from the stored config.
global_defs {
    enable_script_security
}

vrrp_instance nephos-egress {
    state BACKUP
    interface vmbr1.98
    virtual_router_id 98
    priority 150
    advert_int 1
    virtual_ipaddress {
        198.51.100.10
    }
    notify_master "/bin/sh -c 'printf MASTER > /run/nephos-node/vrrp/nephos-egress; ip rule del pref 900 2>/dev/null || true; ip route flush table 98 2>/dev/null || true'" root
    notify_backup "/bin/sh -c 'printf BACKUP > /run/nephos-node/vrrp/nephos-egress; ip rule del pref 900 2>/dev/null || true; ip route flush table 98 2>/dev/null || true'" root
    notify_fault "/bin/sh -c 'printf FAULT > /run/nephos-node/vrrp/nephos-egress'" root
}
"#;
    let no_egress = no_policy();
    assert_eq!(
        render_conf(&[instance("nephos-egress", 150)], &no_egress),
        node_1,
        "node-1's conf must be exactly the reference's shape"
    );

    // node-2 runs the same instance at priority 100; both start BACKUP, so the
    // higher priority holds the VIP, and preemption (keepalived's default)
    // brings it back to node-1 when it returns — no `nopreempt` anywhere.
    let node_2 = node_1.replace("priority 150", "priority 100");
    assert_eq!(
        render_conf(&[instance("nephos-egress", 100)], &no_egress),
        node_2,
        "node-2's conf must differ from node-1's only in priority"
    );

    // The explicit contract (#445): the rendered conf always enables script
    // security — even with no instances — so `--config-test` cannot exit 6 on
    // a conf the agent wrote.
    assert!(
        render_conf(&[instance("nephos-egress", 150)], &no_egress)
            .contains("enable_script_security"),
        "the conf must enable script security for the notify scripts"
    );
    assert!(
        render_conf(&[], &no_egress).contains("enable_script_security"),
        "even an empty conf enables script security"
    );
}

/// A conf `keepalived --config-test` rejects never moves into place: the apply
/// reports the rejection, the conf path stays empty, the temp file is removed,
/// and no systemctl command runs.
#[test]
fn a_bad_conf_is_not_moved_into_place() {
    let rendered = stored(&[instance("nephos-egress", 150)]);
    let (plane, dir) = ka_plane(
        &rendered,
        [
            // The script user exists: no `useradd` runs (#484).
            user_exists(),
            Err(HostError::Failed {
                program: "keepalived".to_owned(),
                code: 1,
                stderr: "Configuration file : Unknown keyword\n".to_owned(),
            }),
        ],
    );
    let error = plane
        .apply(ConfigSection::Keepalived, &rendered, &empty_config())
        .unwrap_err();
    assert!(
        matches!(error, DataPlaneError::Host(HostError::Failed { .. })),
        "the apply must report the config-test rejection, got {error}"
    );
    assert!(
        !dir.path().join("keepalived.conf").exists(),
        "a rejected conf must not be moved into place"
    );
    assert!(
        !tmp_path(dir.path()).exists(),
        "the rejected temp file must be removed"
    );
    // The only host commands were the user check and the check itself: no
    // reload, no stop, no start.
    assert_eq!(
        plane.host().calls(),
        [getent_call(), config_test_call(dir.path())],
        "only the user check and `keepalived --config-test` may run for a rejected conf"
    );
}

/// `systemctl reload keepalived` fails on a unit that is not running, so the
/// plane starts it with `systemctl enable --now keepalived`. A reload that
/// fails while the unit IS running is a real error and propagates.
#[test]
fn inactive_service_is_started() {
    let rendered = stored(&[instance("nephos-egress", 150)]);
    let (plane, dir) = ka_plane(
        &rendered,
        [
            // The script user exists: no `useradd` runs (#484).
            user_exists(),
            // The conf checks.
            Ok(ok("")),
            // `systemctl reload keepalived` fails: the unit is not running.
            Err(HostError::Failed {
                program: "systemctl".to_owned(),
                code: 1,
                stderr: "Job type reload is not applicable for unit keepalived.service.\n"
                    .to_owned(),
            }),
            // `is-active` confirms it: exit 3, the unit is inactive.
            Err(HostError::Failed {
                program: "systemctl".to_owned(),
                code: 3,
                stderr: String::new(),
            }),
            // So the unit is enabled and started.
            Ok(ok("")),
        ],
    );
    plane
        .apply(ConfigSection::Keepalived, &rendered, &empty_config())
        .unwrap();

    // The checked conf moved into place, exactly as rendered, and the state
    // dir the notify commands write to exists.
    assert_eq!(
        fs::read_to_string(dir.path().join("keepalived.conf")).unwrap(),
        render_conf(&[instance("nephos-egress", 150)], &no_policy())
    );
    assert!(dir.path().join("run/vrrp").exists());
    // And the cycle now sees the section in place.
    assert_eq!(
        plane
            .current(ConfigSection::Keepalived, &empty_config())
            .unwrap()
            .as_deref(),
        Some(rendered.as_str())
    );
    assert_eq!(
        plane.host().calls(),
        [
            getent_call(),
            config_test_call(dir.path()),
            call("systemctl", &["reload", "keepalived"]),
            call("systemctl", &["is-active", "--quiet", "keepalived"]),
            call("systemctl", &["enable", "--now", "keepalived"]),
        ],
        "the exact reload-fallback sequence must run"
    );

    // A reload that fails while the unit runs is not an inactive unit: the
    // error propagates and nothing is enabled or started.
    let (plane, dir) = ka_plane(
        &rendered,
        [
            // The script user exists: no `useradd` runs (#484).
            user_exists(),
            // The conf checks.
            Ok(ok("")),
            Err(HostError::Failed {
                program: "systemctl".to_owned(),
                code: 1,
                stderr: "Job for keepalived.service failed because the control process exited \
                         with error code.\n"
                    .to_owned(),
            }),
            // `is-active`: the unit runs, so the reload failure stands.
            Ok(ok("active")),
        ],
    );
    let error = plane
        .apply(ConfigSection::Keepalived, &rendered, &empty_config())
        .unwrap_err();
    assert!(
        matches!(
            error,
            DataPlaneError::Host(HostError::Failed { code: 1, .. })
        ),
        "a failed reload of a running unit must propagate, got {error}"
    );
    assert_eq!(
        plane.host().calls(),
        [
            getent_call(),
            config_test_call(dir.path()),
            call("systemctl", &["reload", "keepalived"]),
            call("systemctl", &["is-active", "--quiet", "keepalived"]),
        ],
        "no enable --now may run when the unit is active"
    );
}

/// No instances: the conf with no `vrrp_instance` blocks lands, and
/// keepalived is stopped, not reloaded.
#[test]
fn empty_instances_stop_keepalived() {
    let empty: Vec<KeepalivedInstance> = Vec::new();
    let rendered = stored(&empty);
    let (plane, dir) = ka_plane(
        &rendered,
        [
            // The script user exists: no `useradd` runs (#484).
            user_exists(),
            // The empty conf checks.
            Ok(ok("")),
            // keepalived is stopped, not reloaded.
            Ok(ok("")),
        ],
    );
    plane
        .apply(ConfigSection::Keepalived, &rendered, &empty_config())
        .unwrap();

    // The header-only conf lands, with no instances in it.
    let conf = fs::read_to_string(dir.path().join("keepalived.conf")).unwrap();
    assert_eq!(conf, render_conf(&empty, &no_policy()));
    assert!(
        !conf.contains("vrrp_instance"),
        "the empty conf has no instances"
    );
    assert_eq!(
        plane.host().calls(),
        [
            getent_call(),
            config_test_call(dir.path()),
            call("systemctl", &["stop", "keepalived"]),
        ],
        "an empty section stops keepalived and reloads nothing"
    );
}

/// #484: with `enable_script_security` in every rendered conf, keepalived
/// refuses the conf when the `keepalived_script` user does not exist. The
/// plane must create it before `--config-test` — the exact command sequence
/// on a host where the user is missing.
#[test]
fn missing_script_user_is_created_before_the_check() {
    let rendered = stored(&[instance("nephos-egress", 150)]);
    let (plane, dir) = ka_plane(
        &rendered,
        [
            // `getent passwd keepalived_script` finds no user.
            user_missing(),
            // The user is created, then the conf checks and reloads.
            Ok(ok("")),
            Ok(ok("")),
            Ok(ok("")),
        ],
    );
    plane
        .apply(ConfigSection::Keepalived, &rendered, &empty_config())
        .unwrap();
    assert_eq!(
        plane.host().calls(),
        [
            getent_call(),
            useradd_call(),
            config_test_call(dir.path()),
            call("systemctl", &["reload", "keepalived"]),
        ],
        "the user must exist before `--config-test` runs"
    );
    // And the conf still lands exactly as rendered.
    assert_eq!(
        fs::read_to_string(dir.path().join("keepalived.conf")).unwrap(),
        render_conf(&[instance("nephos-egress", 150)], &no_policy())
    );
}

/// #484, the idempotency half: when the user already exists, no `useradd`
/// runs, and the cycle sees the section in place — the second `apply-file`
/// plans nothing and prints `nothing to change`.
#[test]
fn existing_script_user_is_a_noop_and_the_cycle_is_settled() {
    let rendered = stored(&[instance("nephos-egress", 150)]);
    let (plane, dir) = ka_plane(
        &rendered,
        [
            // The user exists: `getent` succeeds, nothing else about the
            // user runs.
            user_exists(),
            Ok(ok("")),
            Ok(ok("")),
        ],
    );
    plane
        .apply(ConfigSection::Keepalived, &rendered, &empty_config())
        .unwrap();
    assert_eq!(
        plane.host().calls(),
        [
            getent_call(),
            config_test_call(dir.path()),
            call("systemctl", &["reload", "keepalived"]),
        ],
        "no `useradd` may run when the user already exists"
    );
    // The conf is in place and `current` reports it, so a second cycle plans
    // no section — `apply-file` prints exactly `nothing to change`, and the
    // user check never runs again.
    assert_eq!(
        plane
            .current(ConfigSection::Keepalived, &empty_config())
            .unwrap()
            .as_deref(),
        Some(rendered.as_str())
    );
}

/// #486: with one egress VPC configured, the MASTER notify script installs the
/// policy route — tear down first, the subnet route into the VRF, the
/// connected and default routes out the egress interface, and the `ip rule`
/// last — and the same config always renders the same script, so re-running on
/// every election flip converges instead of drifting (ARC-03).
#[test]
fn the_master_script_installs_the_policy_route_idempotently() {
    let conf = render_conf(&[instance("nephos-egress", 150)], &egress_policy());
    assert_eq!(
        conf,
        render_conf(&[instance("nephos-egress", 150)], &egress_policy()),
        "the same config must render the same script"
    );
    let master = conf
        .lines()
        .find(|line| line.contains("notify_master"))
        .expect("the master notify line");
    assert_eq!(
        master,
        r#"    notify_master "/bin/sh -c 'printf MASTER > /run/nephos-node/vrrp/nephos-egress; ip rule del pref 900 2>/dev/null || true; ip route flush table 98 2>/dev/null || true; ip route replace 172.16.4.0/24 dev vrf_labz table 98 || exit 1; ip route add 198.51.100.0/24 dev vmbr1.98 scope link table 98 || exit 1; ip route add default via 198.51.100.1 dev vmbr1.98 table 98 || exit 1; ip rule add pref 900 from 172.16.4.0/24 lookup 98 || exit 1'" root"#
    );
}

/// #486: the BACKUP notify script only tears the policy down — the VPC's
/// traffic rides the SDN's BGP steering in the VRF table from then on — and
/// never installs: no `replace`, no `add`, no `ip rule add` on the backup.
#[test]
fn the_backup_script_tears_the_policy_route_down() {
    let conf = render_conf(&[instance("nephos-egress", 150)], &egress_policy());
    let backup = conf
        .lines()
        .find(|line| line.contains("notify_backup"))
        .expect("the backup notify line");
    assert_eq!(
        backup,
        r#"    notify_backup "/bin/sh -c 'printf BACKUP > /run/nephos-node/vrrp/nephos-egress; ip rule del pref 900 2>/dev/null || true; ip route flush table 98 2>/dev/null || true'" root"#
    );
    assert!(
        !backup.contains("ip route replace") && !backup.contains("ip rule add"),
        "the backup installs nothing: {backup}"
    );
}

/// The policy table is agent-private: its number mirrors the lab reference's
/// proven 98 and is deliberately not the `virtual_router_id` — a host whose
/// VRRP ids are renumbered keeps the same policy table, and flushing it can
/// never touch the VRF table (e.g. 1001) where BGP/SDN routes live (#486).
#[test]
fn the_policy_table_is_independent_of_the_vrid() {
    let mut renumbered = instance("renumbered", 150);
    renumbered.virtual_router_id = 51;
    let conf = render_conf(&[renumbered], &egress_policy());
    assert!(
        conf.contains("table 98") && conf.contains("lookup 98"),
        "the policy commands must use table 98, not VRID 51: {conf}"
    );
    assert!(
        !conf.contains("table 51") && !conf.contains("lookup 51"),
        "the policy table must not follow the VRID: {conf}"
    );
}
