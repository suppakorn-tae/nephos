//! Golden tests for the keepalived plane: the exact conf text and the exact
//! host commands, against a fake host and a temp dir (nothing on the machine
//! is touched).

use std::fs;
use std::path::{Path, PathBuf};

use nephos_proto::{ConfigSection, KeepalivedInstance};

use super::{KeepalivedPlane, render_conf};
use crate::dataplane::{DataPlane, DataPlaneError, FileDataPlane};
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
    inner.apply(ConfigSection::Keepalived, stored).unwrap();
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

/// The reference's conf for node-1: priority 150, `state BACKUP`, VRID 98, the
/// shared address on the egress VLAN, `advert_int 1`, and `notify` writing
/// MASTER/BACKUP/FAULT into the state dir — plus the `global_defs` block that
/// enables script security, without which `keepalived --config-test` exits 6
/// (SECURITY VIOLATION) on a conf with notify scripts (#445). Node-2 differs
/// only in priority.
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
    notify_master "/bin/sh -c 'printf MASTER > /run/nephos-node/vrrp/nephos-egress'"
    notify_backup "/bin/sh -c 'printf BACKUP > /run/nephos-node/vrrp/nephos-egress'"
    notify_fault "/bin/sh -c 'printf FAULT > /run/nephos-node/vrrp/nephos-egress'"
}
"#;
    assert_eq!(
        render_conf(&[instance("nephos-egress", 150)]),
        node_1,
        "node-1's conf must be exactly the reference's shape"
    );

    // node-2 runs the same instance at priority 100; both start BACKUP, so the
    // higher priority holds the VIP, and preemption (keepalived's default)
    // brings it back to node-1 when it returns — no `nopreempt` anywhere.
    let node_2 = node_1.replace("priority 150", "priority 100");
    assert_eq!(
        render_conf(&[instance("nephos-egress", 100)]),
        node_2,
        "node-2's conf must differ from node-1's only in priority"
    );

    // The explicit contract (#445): the rendered conf always enables script
    // security — even with no instances — so `--config-test` cannot exit 6 on
    // a conf the agent wrote.
    assert!(
        render_conf(&[instance("nephos-egress", 150)]).contains("enable_script_security"),
        "the conf must enable script security for the notify scripts"
    );
    assert!(
        render_conf(&[]).contains("enable_script_security"),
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
        .apply(ConfigSection::Keepalived, &rendered)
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
    plane.apply(ConfigSection::Keepalived, &rendered).unwrap();

    // The checked conf moved into place, exactly as rendered, and the state
    // dir the notify commands write to exists.
    assert_eq!(
        fs::read_to_string(dir.path().join("keepalived.conf")).unwrap(),
        render_conf(&[instance("nephos-egress", 150)])
    );
    assert!(dir.path().join("run/vrrp").exists());
    // And the cycle now sees the section in place.
    assert_eq!(
        plane.current(ConfigSection::Keepalived).unwrap().as_deref(),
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
        .apply(ConfigSection::Keepalived, &rendered)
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
    plane.apply(ConfigSection::Keepalived, &rendered).unwrap();

    // The header-only conf lands, with no instances in it.
    let conf = fs::read_to_string(dir.path().join("keepalived.conf")).unwrap();
    assert_eq!(conf, render_conf(&empty));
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
    plane.apply(ConfigSection::Keepalived, &rendered).unwrap();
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
        render_conf(&[instance("nephos-egress", 150)])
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
    plane.apply(ConfigSection::Keepalived, &rendered).unwrap();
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
        plane.current(ConfigSection::Keepalived).unwrap().as_deref(),
        Some(rendered.as_str())
    );
}
