//! Mock-guest tests for installing add-ons on a running VM: order, status
//! flow, retry, failure reporting, verify failures and the per-VM lease.

mod reconcile;
mod seed;

use std::sync::Arc;
use std::sync::atomic::Ordering;

use nephos_store::{Database, TestDatabase};
use tokio::sync::Notify;

use super::*;
use crate::tests::fresh_database;
use seed::{Planned, ScriptedGuest, exit, install_script, planned, seed, verify_script};

async fn db() -> Option<(TestDatabase, Database)> {
    fresh_database().await
}

type RowState = (String, Option<i32>, Option<String>);

async fn state(pool: &PgPool, vm: Uuid, addon: Uuid) -> RowState {
    sqlx::query_as(
        "select status::text, exit_code, error from vm_addons where vm_id = $1 and addon_id = $2",
    )
    .bind(vm)
    .bind(addon)
    .fetch_one(pool)
    .await
    .expect("read status")
}

fn scripts(names: &[&str]) -> Vec<String> {
    names
        .iter()
        .flat_map(|n| [install_script(n), verify_script(n)])
        .collect()
}

async fn run_once(pool: &PgPool, guest: &ScriptedGuest, vm: Uuid) -> Result<Report, Error> {
    install_on_running_vm(pool, guest, vm, &Options::default()).await
}

#[tokio::test]
async fn installs_in_plan_order_with_the_pinned_version_and_account() {
    let Some((_t, db)) = db().await else { return };
    let plan = [planned("base", &[]), planned("tool", &["base"])];
    let (vm, ids) = seed(db.pool(), "running", &plan).await;
    let guest = ScriptedGuest::default();

    let report = run_once(db.pool(), &guest, vm).await.unwrap();

    assert!(report.all_installed() && report.aborted.is_none());
    assert_eq!(guest.scripts(), scripts(&["base", "tool"]));
    let first = guest.calls.lock().unwrap()[0].clone();
    assert_eq!(
        first[..8],
        [
            "runuser",
            "--user",
            "root",
            "--",
            "env",
            "NEPHOS_ADDON_VERSION=1.2.3",
            "bash",
            "-ec"
        ]
    );
    for id in ids {
        let (status, code, error) = state(db.pool(), vm, id).await;
        assert_eq!((status.as_str(), code, error), ("installed", None, None));
    }
    let times: i64 = sqlx::query_scalar(
        "select count(*) from vm_addons where vm_id = $1 and started_at is not null and finished_at is not null",
    )
    .bind(vm)
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(times, 2);
}

#[tokio::test]
async fn a_retry_skips_installed_and_reruns_only_the_failed() {
    let Some((_t, db)) = db().await else { return };
    let plan = [planned("base", &[]), planned("tool", &["base"])];
    let (vm, ids) = seed(db.pool(), "running", &plan).await;
    let failing = ScriptedGuest::default().on(&install_script("tool"), vec![exit(1, "nope")]);
    let report = run_once(db.pool(), &failing, vm).await.unwrap();
    assert_eq!(report.failed().count(), 1);
    assert_eq!(state(db.pool(), vm, ids[0]).await.0, "installed");
    assert_eq!(state(db.pool(), vm, ids[1]).await.0, "failed");

    let guest = ScriptedGuest::default();
    let report = run_once(db.pool(), &guest, vm).await.unwrap();

    assert_eq!(guest.scripts(), scripts(&["tool"]));
    assert_eq!(report.addons[0].outcome, Outcome::AlreadyInstalled);
    assert_eq!(report.addons[1].outcome, Outcome::Installed);
    assert_eq!(
        state(db.pool(), vm, ids[1]).await,
        ("installed".into(), None, None)
    );

    // a third run has nothing to do
    let idle = ScriptedGuest::default();
    assert!(
        run_once(db.pool(), &idle, vm)
            .await
            .unwrap()
            .all_installed()
    );
    assert!(idle.scripts().is_empty());
}

#[tokio::test]
async fn a_failure_is_recorded_and_does_not_roll_back_the_others() {
    let Some((_t, db)) = db().await else { return };
    let plan = [
        planned("base", &[]),
        planned("broken", &["base"]),
        planned("child", &["broken"]),
        planned("other", &[]),
    ];
    let (vm, ids) = seed(db.pool(), "running", &plan).await;
    let stderr = format!("{}\nlast line", "x".repeat(5000));
    let guest = ScriptedGuest::default().on(&install_script("broken"), vec![exit(7, &stderr)]);

    let report = run_once(db.pool(), &guest, vm).await.unwrap();

    assert_eq!(guest.scripts().len(), 2 + 1 + 2, "child was never started");
    let failed: Vec<_> = report.failed().map(|a| a.name.as_str()).collect();
    assert_eq!(failed, ["broken"]);
    assert_eq!(
        report.addons[2].outcome,
        Outcome::Blocked {
            dependency: "broken".into()
        }
    );
    assert_eq!(report.addons[3].outcome, Outcome::Installed);
    assert!(!report.all_installed());

    let (status, code, error) = state(db.pool(), vm, ids[1]).await;
    assert_eq!((status.as_str(), code), ("failed", Some(7)));
    let error = error.unwrap();
    assert!(
        error.starts_with("install exited with code 7: ..."),
        "{error}"
    );
    assert!(
        error.ends_with("last line") && error.len() < 2100,
        "{}",
        error.len()
    );
    assert_eq!(state(db.pool(), vm, ids[0]).await.0, "installed");
    assert_eq!(state(db.pool(), vm, ids[2]).await.0, "pending");
    assert_eq!(state(db.pool(), vm, ids[3]).await.0, "installed");
}

#[tokio::test]
async fn a_failed_verify_marks_failed_even_when_install_exited_zero() {
    let Some((_t, db)) = db().await else { return };
    let (vm, ids) = seed(db.pool(), "running", &[planned("tool", &[])]).await;
    let guest = ScriptedGuest::default().on(&verify_script("tool"), vec![exit(2, "not on PATH\n")]);

    let report = run_once(db.pool(), &guest, vm).await.unwrap();

    assert_eq!(guest.scripts(), scripts(&["tool"]));
    let (status, code, error) = state(db.pool(), vm, ids[0]).await;
    assert_eq!((status.as_str(), code), ("failed", Some(2)));
    assert_eq!(
        error.as_deref(),
        Some("verify exited with code 2: not on PATH")
    );
    assert!(matches!(
        report.addons[0].outcome,
        Outcome::Failed {
            exit_code: Some(2),
            ..
        }
    ));
}

#[tokio::test]
async fn an_add_on_without_a_verify_script_is_installed_after_install() {
    let Some((_t, db)) = db().await else { return };
    let plan = [Planned {
        verify: false,
        ..planned("plain", &[])
    }];
    let (vm, ids) = seed(db.pool(), "running", &plan).await;
    let guest = ScriptedGuest::default();
    run_once(db.pool(), &guest, vm).await.unwrap();
    assert_eq!(guest.scripts(), [install_script("plain")]);
    assert_eq!(state(db.pool(), vm, ids[0]).await.0, "installed");
}

#[tokio::test]
async fn a_stale_installing_row_is_started_again() {
    let Some((_t, db)) = db().await else { return };
    let (vm, ids) = seed(db.pool(), "running", &[planned("tool", &[])]).await;
    sqlx::query("update vm_addons set status = 'installing', started_at = now() where vm_id = $1")
        .bind(vm)
        .execute(db.pool())
        .await
        .unwrap();
    let guest = ScriptedGuest::default();
    run_once(db.pool(), &guest, vm).await.unwrap();
    assert_eq!(guest.scripts(), scripts(&["tool"]));
    assert_eq!(state(db.pool(), vm, ids[0]).await.0, "installed");
}

#[tokio::test]
async fn a_command_that_did_not_finish_fails_the_add_on_and_stops_the_run() {
    for error in [
        GuestError::Unavailable {
            message: "QEMU guest agent is not running".into(),
            pid: None,
        },
        GuestError::Timeout { secs: 1800, pid: 7 },
    ] {
        let Some((_t, db)) = db().await else { return };
        let plan = [planned("a", &[]), planned("b", &[])];
        let (vm, ids) = seed(db.pool(), "running", &plan).await;
        let guest = ScriptedGuest::default().on(&install_script("a"), vec![Err(error.clone())]);

        let report = run_once(db.pool(), &guest, vm).await.unwrap();

        assert_eq!(guest.scripts().len(), 1, "no second command after {error}");
        assert!(
            report
                .aborted
                .as_deref()
                .unwrap()
                .contains(&error.to_string())
        );
        assert_eq!(report.addons[1].outcome, Outcome::NotRun);
        let (status, code, message) = state(db.pool(), vm, ids[0]).await;
        assert_eq!((status.as_str(), code), ("failed", None));
        assert_eq!(message.unwrap(), format!("install: {error}"));
        assert_eq!(state(db.pool(), vm, ids[1]).await.0, "pending");
    }
}

#[tokio::test]
async fn two_runs_on_one_vm_never_overlap() {
    let Some((_t, db)) = db().await else { return };
    let plan = [planned("a", &[]), planned("b", &[])];
    let (vm, ids) = seed(db.pool(), "running", &plan).await;
    let gate = Arc::new(Notify::new());
    let guest = Arc::new(ScriptedGuest {
        gate: Some(gate.clone()),
        ..Default::default()
    });

    let first = {
        let (pool, guest) = (db.pool().clone(), guest.clone());
        tokio::spawn(async move { run_once(&pool, &guest, vm).await })
    };
    guest.entered.notified().await;
    // the first run is inside the guest: its row is `installing`
    assert_eq!(state(db.pool(), vm, ids[0]).await.0, "installing");
    assert_eq!(state(db.pool(), vm, ids[1]).await.0, "pending");

    let second = run_once(db.pool(), &guest, vm).await;
    assert!(
        matches!(second, Err(Error::Busy(id)) if id == vm),
        "{second:?}"
    );
    // the lease is per VM: another VM is not Busy (it is just unknown here)
    let other = run_once(db.pool(), &ScriptedGuest::default(), Uuid::now_v7()).await;
    assert!(matches!(other, Err(Error::UnknownVm(_))), "{other:?}");

    while !first.is_finished() {
        gate.notify_one();
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    let report = first.await.unwrap().unwrap();
    assert!(report.all_installed());
    assert_eq!(guest.max_active.load(Ordering::SeqCst), 1);
    assert_eq!(guest.scripts(), scripts(&["a", "b"]));

    // the lease is free again
    let again = ScriptedGuest::default();
    assert!(
        run_once(db.pool(), &again, vm)
            .await
            .unwrap()
            .all_installed()
    );
}

#[tokio::test]
async fn a_vm_that_is_not_running_or_unknown_is_refused() {
    let Some((_t, db)) = db().await else { return };
    let (vm, ids) = seed(db.pool(), "stopped", &[planned("tool", &[])]).await;
    let guest = ScriptedGuest::default();
    let error = run_once(db.pool(), &guest, vm).await.unwrap_err();
    assert!(
        matches!(error, Error::NotRunning(id) if id == vm),
        "{error:?}"
    );
    let error = run_once(db.pool(), &guest, Uuid::now_v7())
        .await
        .unwrap_err();
    assert!(matches!(error, Error::UnknownVm(_)));
    assert!(guest.scripts().is_empty());
    assert_eq!(state(db.pool(), vm, ids[0]).await.0, "pending");
}

#[test]
fn stderr_tails_are_cut_on_a_character_boundary() {
    assert_eq!(tail("  short\n"), "short");
    let text = format!("{}é{}", "a".repeat(10), "é".repeat(TAIL_BYTES));
    let cut = tail(&text);
    assert!(cut.starts_with("...") && cut.len() <= TAIL_BYTES + 3);
    assert_eq!(
        describe(
            "install",
            &GuestOutput {
                exit_code: None,
                signal: Some(9),
                stderr: String::new()
            }
        ),
        "install was killed by signal 9 (no stderr output)"
    );
}
