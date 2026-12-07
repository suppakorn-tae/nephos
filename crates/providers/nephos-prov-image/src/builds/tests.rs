//! Tests for the build store and the labelling rules (IMG-09, issue #40).
//!
//! Store tests start their own fresh database and return early when no test
//! PostgreSQL is reachable (the harness prints why).

use super::model::{TestResult, TestSignals};
use super::store;
use crate::testutil::{Seed, fresh_db, hold_template_vmid, seed_build, seed_release};
use uuid::Uuid;

// ---- pure labelling rules (IMG-09) ---------------------------------------

#[test]
fn signals_label_full_only_when_everything_answers() {
    let all = TestSignals {
        booted: true,
        console: true,
        agent: true,
        cloud_init: true,
    };
    assert_eq!(all.label(), TestResult::Full);
}

#[test]
fn signals_label_basic_when_the_guest_stays_silent() {
    // Boots and the console works, but neither of the two answers.
    let boots = TestSignals {
        booted: true,
        console: true,
        ..Default::default()
    };
    assert_eq!(boots.label(), TestResult::Basic);

    // The agent answers but cloud-init never reports done.
    let no_ci = TestSignals {
        booted: true,
        console: true,
        agent: true,
        cloud_init: false,
    };
    assert_eq!(no_ci.label(), TestResult::Basic);

    // cloud-init finished but there is no agent to ask.
    let no_agent = TestSignals {
        booted: true,
        console: true,
        agent: false,
        cloud_init: true,
    };
    assert_eq!(no_agent.label(), TestResult::Basic);
}

#[test]
fn signals_label_failed_when_it_does_not_even_boot() {
    // Everything after the boot would have answered, but the VM never runs.
    let never_boots = TestSignals {
        booted: false,
        console: true,
        agent: true,
        cloud_init: true,
    };
    assert_eq!(never_boots.label(), TestResult::Failed);

    // It runs, but not even the console works.
    let no_console = TestSignals {
        booted: true,
        console: false,
        agent: true,
        cloud_init: true,
    };
    assert_eq!(no_console.label(), TestResult::Failed);

    assert_eq!(TestSignals::default().label(), TestResult::Failed);
}

#[test]
fn only_full_builds_are_selectable_for_vm_create() {
    assert!(TestResult::Full.is_selectable_for_vm_create());
    for not_full in [TestResult::Pending, TestResult::Basic, TestResult::Failed] {
        assert!(
            !not_full.is_selectable_for_vm_create(),
            "{not_full:?} must not back a new VM (issue #40)"
        );
    }
}

// ---- store against a real database ---------------------------------------

#[tokio::test]
async fn get_build_for_testing_reads_the_row_with_the_distro() {
    let Some((_test, db)) = fresh_db().await else {
        eprintln!("skip: no test PostgreSQL reachable");
        return;
    };
    let pool = db.pool();
    let release_id = seed_release(pool, "ubuntu-24").await;
    let build_id = seed_build(
        pool,
        release_id,
        &Seed {
            template_vmid: Some(10_500),
            ..Default::default()
        },
    )
    .await;

    let build = store::get_build_for_testing(pool, build_id)
        .await
        .expect("build readable");
    assert_eq!(build.id, build_id);
    assert_eq!(build.release_id, release_id);
    assert_eq!(build.serial, "20261203");
    assert_eq!(build.distro, "ubuntu");
    assert_eq!(build.template_vmid, Some(10_500));
    assert_eq!(build.test_result, TestResult::Pending);
    assert_eq!(build.tested_at, None);

    let missing = store::get_build_for_testing(pool, Uuid::now_v7()).await;
    assert!(matches!(missing, Err(super::Error::NotFound)));
}

#[tokio::test]
async fn insert_build_is_idempotent_for_the_same_serial() {
    let Some((_test, db)) = fresh_db().await else {
        eprintln!("skip: no test PostgreSQL reachable");
        return;
    };
    let pool = db.pool();
    let release_id = seed_release(pool, "ubuntu-24").await;
    // The download flow allocates the VMID first; the build references it.
    hold_template_vmid(pool, 10_501).await;

    let first = store::insert_build(
        pool,
        release_id,
        "20261203",
        "new_release",
        Some(10_501),
        Some("backup-nfs:import/i.qcow2"),
    )
    .await
    .expect("insert");
    // Running the download step twice gives the same build, not a second
    // row (ARC-03): same id, same everything the catalog shows.
    let second = store::insert_build(pool, release_id, "20261203", "security", None, None)
        .await
        .expect("re-insert");
    assert_eq!(first.id, second.id);
    assert_eq!(second.test_result, TestResult::Pending);
    // The template assigned earlier survives a re-insert without one.
    let build = store::get_build_for_testing(pool, first.id)
        .await
        .expect("still there");
    assert_eq!(build.template_vmid, Some(10_501));

    let rows = sqlx::query_scalar::<_, i64>("select count(*) from image_builds")
        .fetch_one(pool)
        .await
        .expect("count");
    assert_eq!(rows, 1, "the same serial is one build, not two");
}

#[tokio::test]
async fn record_test_result_stores_label_time_and_packages() {
    let Some((_test, db)) = fresh_db().await else {
        eprintln!("skip: no test PostgreSQL reachable");
        return;
    };
    let pool = db.pool();
    let release_id = seed_release(pool, "ubuntu-24").await;
    let build_id = seed_build(pool, release_id, &Seed::default()).await;

    let packages = serde_json::json!([
        { "name": "linux", "version": "6.8.0-45" },
        { "name": "openssh-server", "version": "1:9.6p1" },
    ]);
    store::record_test_result(pool, build_id, TestResult::Full, Some(packages.clone()))
        .await
        .expect("record");

    let build = store::get_build_for_testing(pool, build_id)
        .await
        .expect("build");
    assert_eq!(build.test_result, TestResult::Full);
    assert!(build.tested_at.is_some(), "the test time is kept (AD-11)");

    let stored =
        sqlx::query_scalar::<_, String>("select packages::text from image_builds where id = $1")
            .bind(build_id)
            .fetch_one(pool)
            .await
            .expect("packages");
    let round: serde_json::Value = serde_json::from_str(&stored).expect("json round trip");
    assert_eq!(round, packages, "the list the agent read is kept whole");

    // A second test boot of the same build records its result again without
    // duplicating anything (the row is still one build).
    store::record_test_result(pool, build_id, TestResult::Basic, None)
        .await
        .expect("re-record");
    let build = store::get_build_for_testing(pool, build_id)
        .await
        .expect("build");
    assert_eq!(build.test_result, TestResult::Basic);

    let missing = store::record_test_result(pool, Uuid::now_v7(), TestResult::Full, None).await;
    assert!(matches!(missing, Err(super::Error::NotFound)));
}

#[tokio::test]
async fn latest_selectable_build_resolves_the_newest_full_only() {
    let Some((_test, db)) = fresh_db().await else {
        eprintln!("skip: no test PostgreSQL reachable");
        return;
    };
    let pool = db.pool();
    let release_id = seed_release(pool, "ubuntu-24").await;

    // The oldest is the only selectable build; everything newer is not for a
    // VM create (issue #40): Basic, Pending, Failed, and a Full one trimmed
    // away.
    let full_old = seed_build(
        pool,
        release_id,
        &Seed {
            serial: "20261101",
            label: "full",
            pulled_minutes: 50,
            ..Default::default()
        },
    )
    .await;
    for (serial, label, minutes, removed) in [
        ("20261110", "basic", 40, false),
        ("20261111", "pending", 30, false),
        ("20261112", "failed", 20, false),
        ("20261113", "full", 10, true),
    ] {
        seed_build(
            pool,
            release_id,
            &Seed {
                serial,
                label,
                pulled_minutes: minutes,
                removed,
                ..Default::default()
            },
        )
        .await;
    }

    let picked = store::latest_selectable_build(pool, release_id)
        .await
        .expect("query")
        .expect("the Full build is offered");
    assert_eq!(picked.id, full_old);
    assert_eq!(picked.serial, "20261101");
    assert_eq!(picked.test_result, TestResult::Full);

    // A release whose builds are all unlabelled or unusable offers nothing.
    let empty_release = seed_release(pool, "debian-13").await;
    seed_build(
        pool,
        empty_release,
        &Seed {
            label: "basic",
            ..Default::default()
        },
    )
    .await;
    assert!(
        store::latest_selectable_build(pool, empty_release)
            .await
            .expect("query")
            .is_none()
    );
}
