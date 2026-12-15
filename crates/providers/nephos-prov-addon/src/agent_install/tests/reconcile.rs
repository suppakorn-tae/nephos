//! Create-time (cloud-init) rows are only verified, and a command that did not
//! finish is resumed by PID instead of being started again.

use super::seed::{ScriptedGuest, exit, install_script, planned, seed, verify_script};
use super::*;

async fn make_cloud_init(pool: &PgPool, vm: Uuid) {
    sqlx::query("update vm_addons set delivery = 'cloud_init' where vm_id = $1")
        .bind(vm)
        .execute(pool)
        .await
        .expect("mark cloud-init");
}

#[tokio::test]
async fn a_vm_created_with_add_ons_runs_no_install_script_a_second_time() {
    let Some((_t, db)) = db().await else { return };
    let plan = [planned("base", &[]), planned("tool", &["base"])];
    let (vm, ids) = seed(db.pool(), "running", &plan).await;
    make_cloud_init(db.pool(), vm).await;
    let guest = ScriptedGuest::default();

    let report = run_once(db.pool(), &guest, vm).await.unwrap();

    assert!(report.all_installed());
    assert_eq!(
        guest.scripts(),
        [verify_script("base"), verify_script("tool")]
    );
    for id in ids {
        assert_eq!(state(db.pool(), vm, id).await.0, "installed");
    }
    // Installed rows are skipped on the next run: nothing runs at all.
    let again = ScriptedGuest::default();
    run_once(db.pool(), &again, vm).await.unwrap();
    assert!(again.scripts().is_empty());
}

#[tokio::test]
async fn a_failed_verify_of_a_create_time_row_never_falls_back_to_install() {
    let Some((_t, db)) = db().await else { return };
    let (vm, ids) = seed(db.pool(), "running", &[planned("base", &[])]).await;
    make_cloud_init(db.pool(), vm).await;
    let guest = ScriptedGuest::default().on(&verify_script("base"), vec![exit(1, "missing")]);

    let report = run_once(db.pool(), &guest, vm).await.unwrap();

    assert_eq!(report.failed().count(), 1);
    assert_eq!(state(db.pool(), vm, ids[0]).await.0, "failed");
    let retry = run_once(db.pool(), &guest, vm).await.unwrap();
    assert_eq!(retry.failed().count(), 1);
    assert!(!guest.scripts().contains(&install_script("base")));
}

#[tokio::test]
async fn a_create_time_row_without_a_verify_script_fails_closed() {
    let Some((_t, db)) = db().await else { return };
    let mut item = planned("base", &[]);
    item.verify = false;
    let (vm, ids) = seed(db.pool(), "running", &[item]).await;
    make_cloud_init(db.pool(), vm).await;
    let guest = ScriptedGuest::default();

    let report = run_once(db.pool(), &guest, vm).await.unwrap();

    assert!(guest.scripts().is_empty());
    assert_eq!(report.failed().count(), 1);
    assert_eq!(state(db.pool(), vm, ids[0]).await.0, "failed");
}

#[tokio::test]
async fn a_retry_after_a_timeout_waits_on_the_stored_pid() {
    let Some((_t, db)) = db().await else { return };
    let (vm, ids) = seed(db.pool(), "running", &[planned("base", &[])]).await;
    let guest = ScriptedGuest::default().on(
        &install_script("base"),
        vec![Err(GuestError::Timeout { secs: 1, pid: 4242 }), exit(0, "")],
    );

    let first = run_once(db.pool(), &guest, vm).await.unwrap();
    assert!(first.aborted.is_some());
    let stored: (Option<i64>, Option<String>) =
        sqlx::query_as("select agent_pid, agent_stage from vm_addons where vm_id = $1")
            .bind(vm)
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!(stored, (Some(4242), Some("install".into())));

    let second = run_once(db.pool(), &guest, vm).await.unwrap();

    assert!(second.all_installed());
    assert_eq!(
        *guest.resumes.lock().unwrap(),
        [None, Some(4242), None],
        "install resumed by PID, then verify started fresh"
    );
    assert_eq!(
        guest.scripts(),
        [
            install_script("base"),
            install_script("base"),
            verify_script("base")
        ]
    );
    let cleared: (Option<i64>, Option<String>) =
        sqlx::query_as("select agent_pid, agent_stage from vm_addons where vm_id = $1")
            .bind(vm)
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!(cleared, (None, None));
    assert_eq!(state(db.pool(), vm, ids[0]).await.0, "installed");
}

#[tokio::test]
async fn a_timed_out_verify_resumes_without_running_install_again() {
    let Some((_t, db)) = db().await else { return };
    let (vm, _) = seed(db.pool(), "running", &[planned("base", &[])]).await;
    let guest = ScriptedGuest::default().on(
        &verify_script("base"),
        vec![
            Err(GuestError::NeverExits { polls: 3, pid: 99 }),
            exit(0, ""),
        ],
    );

    run_once(db.pool(), &guest, vm).await.unwrap();
    let second = run_once(db.pool(), &guest, vm).await.unwrap();

    assert!(second.all_installed());
    assert_eq!(
        guest.scripts(),
        [
            install_script("base"),
            verify_script("base"),
            verify_script("base")
        ]
    );
    assert_eq!(*guest.resumes.lock().unwrap(), [None, None, Some(99)]);
}
