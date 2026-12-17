//! An import that waits over six hours is flagged in `jobs.last_error` and the log; failures and success reset it.

use std::io::{self, Write};
use std::sync::{Arc, Mutex};
use tracing::instrument::WithSubscriber;

use super::image_import::{failing_reconciler, make_due, release_clone, seed};
use super::*;

#[derive(Clone, Default)]
struct LogBuffer(Arc<Mutex<Vec<u8>>>);

impl Write for LogBuffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// One due run of `reconciler`, with what it logged.
async fn run_logged(
    pool: &sqlx::PgPool,
    reconciler: &Reconciler,
) -> (Option<ReconcileOutcome>, String) {
    make_due(pool).await;
    let buffer = LogBuffer::default();
    let writer = buffer.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    let outcome = reconciler
        .run_once()
        .with_subscriber(subscriber)
        .await
        .expect("a wait is not an error");
    let logs = String::from_utf8(buffer.0.lock().unwrap().clone()).unwrap();
    (outcome, logs)
}

/// No worker and a test clone left: every run waits (cleanup is pending).
fn waiting_reconciler(pool: &sqlx::PgPool) -> Reconciler {
    Reconciler::new(pool.clone(), Queue::new(pool), Registry::new())
}

type WaitRow = (Option<String>, bool, bool, i32);

/// `(last_error, wait_since set, wait_warned_at set, attempts)` of the one import job.
async fn wait_state(pool: &sqlx::PgPool) -> WaitRow {
    sqlx::query_as(
        "select last_error, wait_since is not null, wait_warned_at is not null, attempts
         from jobs where job_type = 'image_import'",
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn set_streak(pool: &sqlx::PgPool, since_hours: &str, warned_minutes: Option<i32>) {
    sqlx::query(
        "update jobs set wait_since = now() - ($1 || ' hours')::interval,
             wait_warned_at = now() - ($2 || ' minutes')::interval
         where job_type = 'image_import'",
    )
    .bind(since_hours)
    .bind(warned_minutes.map(|m| m.to_string()))
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn a_short_wait_starts_the_streak_without_flagging_it() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    seed(pool).await;
    let reconciler = waiting_reconciler(pool);

    let (outcome, logs) = run_logged(pool, &reconciler).await;
    assert!(matches!(outcome, Some(ReconcileOutcome::Waiting { .. })));
    assert_eq!(wait_state(pool).await, (None, true, false, 0));
    assert!(!logs.contains("more than six hours"), "{logs}");

    // Five hours in: still not flagged, and the streak start does not move.
    set_streak(pool, "5", None).await;
    let (_, logs) = run_logged(pool, &reconciler).await;
    assert_eq!(wait_state(pool).await, (None, true, false, 0));
    assert!(!logs.contains("more than six hours"), "{logs}");
    let hours: f64 = sqlx::query_scalar(
        "select extract(epoch from now() - wait_since)::float8 / 3600 from jobs",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert!((5.0..5.1).contains(&hours), "{hours}");
}

#[tokio::test]
async fn a_wait_over_six_hours_sets_last_error_and_warns_hourly() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let (build, _op) = seed(pool).await;
    let reconciler = waiting_reconciler(pool);
    run_logged(pool, &reconciler).await;

    set_streak(pool, "7", None).await;
    let (outcome, logs) = run_logged(pool, &reconciler).await;
    assert!(matches!(outcome, Some(ReconcileOutcome::Waiting { .. })));
    let (last_error, since, warned, attempts) = wait_state(pool).await;
    let last_error = last_error.expect("a wait over six hours is queryable");
    assert!(
        last_error.starts_with(
            "waiting for cleanup of a test clone or transfer (no import worker) since 20"
        ) && last_error.ends_with('Z'),
        "{last_error}"
    );
    assert!(
        since && warned,
        "the streak is kept and the warning stamped"
    );
    assert_eq!(attempts, 0, "a wait is not a failed attempt");
    assert!(logs.contains("WARN"), "{logs}");
    assert!(logs.contains("waiting for more than six hours"), "{logs}");
    assert!(logs.contains(&build.to_string()), "{logs}");
    assert!(logs.contains("cleanup of a test clone"), "{logs}");

    // The same hour: flagged still, but no second WARN.
    set_streak(pool, "7", Some(10)).await;
    let (_, logs) = run_logged(pool, &reconciler).await;
    assert!(wait_state(pool).await.0.is_some());
    assert!(!logs.contains("more than six hours"), "{logs}");

    // An hour later: warned again.
    set_streak(pool, "8", Some(61)).await;
    let (_, logs) = run_logged(pool, &reconciler).await;
    assert!(logs.contains("more than six hours"), "{logs}");
    assert!(logs.contains(&build.to_string()), "{logs}");
}

#[tokio::test]
async fn a_failed_attempt_ends_the_streak() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    seed(pool).await;
    run_logged(pool, &waiting_reconciler(pool)).await;
    set_streak(pool, "7", Some(5)).await;
    run_logged(pool, &waiting_reconciler(pool)).await;
    assert!(wait_state(pool).await.0.is_some());

    // The worker cannot reach Proxmox: a real failure replaces the wait text.
    make_due(pool).await;
    assert!(failing_reconciler(pool).run_once().await.is_err());
    let (last_error, since, warned, attempts) = wait_state(pool).await;
    assert!(last_error.expect("kept").contains("project image import"));
    assert_eq!((since, warned, attempts), (false, false, 1));

    // Waiting again starts a new streak: nothing is flagged.
    let (_, logs) = run_logged(pool, &waiting_reconciler(pool)).await;
    assert_eq!(wait_state(pool).await, (None, true, false, 0));
    assert!(!logs.contains("more than six hours"), "{logs}");
}

#[tokio::test]
async fn a_finished_import_leaves_no_wait_text() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    seed(pool).await;
    let reconciler = waiting_reconciler(pool);
    run_logged(pool, &reconciler).await;
    set_streak(pool, "7", Some(5)).await;
    run_logged(pool, &reconciler).await;
    assert!(wait_state(pool).await.0.is_some());

    release_clone(pool).await;
    let (outcome, _) = run_logged(pool, &reconciler).await;
    assert_eq!(outcome, Some(ReconcileOutcome::Current));
    let left: i64 = sqlx::query_scalar("select count(*) from jobs where job_type = 'image_import'")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(left, 0, "the job and its wait text are gone");
}
