//! Image-import failures keep their error and attempts, back off, and settle after the budget.

use super::*;
use nephos_prov_image::import::ImportWorker;
use pve_client::{Config, PveClient};

/// A reconciler whose import worker cannot reach Proxmox, so every attempt fails.
pub(super) fn failing_reconciler(pool: &sqlx::PgPool) -> Reconciler {
    // Nothing listens on port 1: each Proxmox request is refused at once.
    let config = Config::new("http://127.0.0.1:1", "nephos@pve!test", "test-token").unwrap();
    let worker = ImportWorker::configured(PveClient::new(config).unwrap());
    Reconciler::new(pool.clone(), Queue::new(pool), Registry::new()).with_image_import(worker)
}

/// A pending URL import with a test-clone checkpoint (the guard keeps it until the clone is
/// gone; Proxmox is unreachable, so a run fails), its job, and a running operation that points at the build.
pub(super) async fn seed(pool: &sqlx::PgPool) -> (Uuid, Uuid) {
    sqlx::query("insert into vmids (vmid, purpose) values (10001, 'template'), (10002, 'vm')")
        .execute(pool)
        .await
        .unwrap();
    let build: Uuid = sqlx::query_scalar(
        "with p as (insert into projects (name) values ('images') returning id),
         r as (insert into image_releases (project_id, distro, release, display_name)
               select id, 'custom', 'custom-image', 'Custom image' from p returning id)
         insert into image_builds (release_id, serial, reason, checksum, import_url, size_bytes,
                                   nas_volid, import_download_node, import_download_storage,
                                   template_vmid, import_test_vmid, import_test_started_at)
         select id, '1', 'manual', $1, 'https://example.com/image.qcow2', 1024,
                'nas:import/image.qcow2', 'node-1', 'nas', 10001, 10002,
                now() - interval '3 minutes' from r returning id",
    )
    .bind(format!("sha256:{}", "ab".repeat(32)))
    .fetch_one(pool)
    .await
    .unwrap();
    Queue::new(pool)
        .enqueue(&NewJob::new(
            "image_import",
            format!("image_import:{build}"),
        ))
        .await
        .unwrap();
    let operation: Uuid = sqlx::query_scalar(
        "insert into operations (resource_kind, resource_name, action, status, image_build_id)
         values ('image', 'custom-image', 'import', 'running', $1) returning id",
    )
    .bind(build)
    .fetch_one(pool)
    .await
    .unwrap();
    (build, operation)
}

/// The test clone is gone: the guarded cleanup may now fail the build.
pub(super) async fn release_clone(pool: &sqlx::PgPool) {
    sqlx::query("update image_builds set import_test_vmid = null")
        .execute(pool)
        .await
        .unwrap();
}

pub(super) async fn make_due(pool: &sqlx::PgPool) {
    sqlx::query("update jobs set run_after = clock_timestamp() where job_type = 'image_import'")
        .execute(pool)
        .await
        .unwrap();
}

/// `(attempts, last_error, seconds until due)` of the one import job.
async fn job_state(pool: &sqlx::PgPool) -> (i32, Option<String>, f64) {
    sqlx::query_as(
        "select attempts, last_error, extract(epoch from run_after - clock_timestamp())::float8
         from jobs where job_type = 'image_import'",
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn a_failed_import_keeps_its_error_and_attempts_and_backs_off() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let (_build, _op) = seed(pool).await;
    let reconciler = failing_reconciler(pool);

    let mut waits = Vec::new();
    for attempt in 1..=4 {
        make_due(pool).await;
        assert!(
            reconciler.run_once().await.is_err(),
            "attempt {attempt} fails"
        );
        let (attempts, last_error, wait) = job_state(pool).await;
        assert_eq!(attempts, attempt);
        let last_error = last_error.expect("the failure is stored");
        assert!(last_error.contains("project image import"), "{last_error}");
        waits.push(wait);
    }
    // 60 s doubling, plus a deterministic jitter below 60 s.
    assert!((55.0..125.0).contains(&waits[0]), "{waits:?}");
    for pair in waits.windows(2) {
        assert!(pair[1] > pair[0], "backoff grows: {waits:?}");
    }
    assert!(waits[3] > 400.0, "{waits:?}");
}

#[tokio::test]
async fn the_backoff_is_capped_at_thirty_minutes() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    seed(pool).await;
    let reconciler = failing_reconciler(pool);
    sqlx::query("update jobs set attempts = 8 where job_type = 'image_import'")
        .execute(pool)
        .await
        .unwrap();
    make_due(pool).await;
    assert!(reconciler.run_once().await.is_err());
    let (attempts, _, wait) = job_state(pool).await;
    assert_eq!(attempts, 9);
    assert!((1700.0..=1800.0).contains(&wait), "{wait}");
}

#[tokio::test]
async fn the_tenth_failed_attempt_settles_the_import_as_failed() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let (build, operation) = seed(pool).await;
    let reconciler = failing_reconciler(pool);

    for attempt in 1..=9 {
        make_due(pool).await;
        assert!(reconciler.run_once().await.is_err(), "attempt {attempt}");
    }
    let (result,): (String,) =
        sqlx::query_as("select test_result::text from image_builds where id = $1")
            .bind(build)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(result, "pending", "still retrying after nine failures");

    // The clone is cleaned up before the tenth failure: the guard lets it settle.
    release_clone(pool).await;
    make_due(pool).await;
    let worker = WorkerId::generate();
    let job = Queue::new(pool)
        .claim(&worker, StdDuration::from_secs(60))
        .await
        .unwrap()
        .expect("the job is due");
    assert_eq!(job.attempts, 9);
    let error = Error::ImageImport(nephos_prov_image::import::Error::NoStorage);
    let outcome = reconciler
        .import_failed(&job, &worker, build, error)
        .await
        .unwrap();
    let ReconcileOutcome::Errored { reason } = outcome else {
        panic!("the tenth failure settles the import: {outcome:?}");
    };

    let (result,): (String,) =
        sqlx::query_as("select test_result::text from image_builds where id = $1")
            .bind(build)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(result, "failed");
    let (status, message): (String, Option<String>) =
        sqlx::query_as("select status::text, error_message from operations where id = $1")
            .bind(operation)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(status, "failed");
    assert_eq!(message.as_deref(), Some(reason.as_str()));
    let jobs: i64 = sqlx::query_scalar("select count(*) from jobs where job_type = 'image_import'")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(jobs, 0, "no more retries");
    assert!(reconciler.run_once().await.unwrap().is_none());
}

#[tokio::test]
async fn a_spent_budget_keeps_retrying_while_cleanup_is_pending() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let (_build, operation) = seed(pool).await;
    let reconciler = failing_reconciler(pool);
    sqlx::query("update jobs set attempts = 12 where job_type = 'image_import'")
        .execute(pool)
        .await
        .unwrap();
    make_due(pool).await;
    assert!(reconciler.run_once().await.is_err());
    let (attempts, last_error, wait) = job_state(pool).await;
    assert_eq!(attempts, 13);
    assert!(last_error.is_some());
    assert!((1700.0..=1800.0).contains(&wait), "{wait}");
    let (status,): (String,) = sqlx::query_as("select status::text from operations where id = $1")
        .bind(operation)
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(
        status, "running",
        "the operation is not failed while a test clone remains"
    );
}

#[tokio::test]
async fn a_waiting_requeue_and_a_success_clear_the_failure() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let (build, _op) = seed(pool).await;
    assert!(failing_reconciler(pool).run_once().await.is_err());
    assert_eq!(job_state(pool).await.0, 1);

    // A read-only cluster is a wait, not a failure: the budget starts over.
    let gate = ClusterGate::new();
    gate.set_quorate(false);
    let waiting =
        Reconciler::new(pool.clone(), Queue::new(pool), Registry::new()).with_gate(gate.clone());
    make_due(pool).await;
    assert!(matches!(
        waiting.run_once().await.unwrap(),
        Some(ReconcileOutcome::Waiting { .. })
    ));
    let (attempts, last_error, _) = job_state(pool).await;
    assert_eq!((attempts, last_error), (0, None));

    // A failure again, then a run that finishes: the job and its error are gone.
    make_due(pool).await;
    assert!(failing_reconciler(pool).run_once().await.is_err());
    assert_eq!(job_state(pool).await.0, 1);
    release_clone(pool).await;
    make_due(pool).await;
    let finishing = Reconciler::new(pool.clone(), Queue::new(pool), Registry::new());
    assert_eq!(
        finishing.run_once().await.unwrap(),
        Some(ReconcileOutcome::Current)
    );
    let left: i64 = sqlx::query_scalar("select count(*) from jobs where job_type = 'image_import'")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(left, 0);
    let (result,): (String,) =
        sqlx::query_as("select test_result::text from image_builds where id = $1")
            .bind(build)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(result, "failed", "no worker: the unreachable build settles");
}

/// An import that is only waiting (cleanup or a copy still in progress) is not
/// failing: it is requeued without an attempt or an error, however often it runs.
#[tokio::test]
async fn waits_never_count_toward_the_budget() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let (build, operation) = seed(pool).await;
    // No worker is installed and the test clone remains: the guarded cleanup
    // cannot settle the build, so each run waits.
    let reconciler = Reconciler::new(pool.clone(), Queue::new(pool), Registry::new());
    for run in 1..=20 {
        make_due(pool).await;
        let outcome = reconciler.run_once().await.expect("a wait is not an error");
        assert!(
            matches!(outcome, Some(ReconcileOutcome::Waiting { .. })),
            "run {run}: {outcome:?}"
        );
        let (attempts, last_error, wait) = job_state(pool).await;
        assert_eq!((attempts, last_error), (0, None), "run {run}");
        assert!(
            (1700.0..=1800.0).contains(&wait),
            "no worker: rechecks at the capped backoff, not every minute: {wait}"
        );
    }
    let (result, status): (String, String) = sqlx::query_as(
        "select b.test_result::text, o.status::text from image_builds b, operations o
         where b.id = $1 and o.id = $2",
    )
    .bind(build)
    .bind(operation)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!((result.as_str(), status.as_str()), ("pending", "running"));
}

/// A refusal on the transfer path is a real failure: attempts rise and the
/// error is kept, so a permanently refused import is not a silent wait.
#[tokio::test]
async fn a_refused_transfer_counts_as_a_failure() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let (build, _op) = seed(pool).await;
    // No test clone or template yet: the run goes to the transfer, where Proxmox answers 401.
    sqlx::query(
        "update image_builds set import_test_vmid = null, import_test_started_at = null,
                template_vmid = null",
    )
    .execute(pool)
    .await
    .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = axum::Router::new().fallback(|| async { axum::http::StatusCode::UNAUTHORIZED });
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let config = Config::new(&format!("http://{addr}"), "nephos@pve!test", "test-token").unwrap();
    let worker = ImportWorker::configured(PveClient::new(config).unwrap());
    let reconciler =
        Reconciler::new(pool.clone(), Queue::new(pool), Registry::new()).with_image_import(worker);

    for attempt in 1..=3 {
        make_due(pool).await;
        let ran = reconciler.run_once().await;
        assert!(ran.is_err(), "attempt {attempt}: {ran:?}");
        let (attempts, last_error, wait) = job_state(pool).await;
        assert_eq!(attempts, attempt);
        assert!(last_error.expect("stored").contains("401"));
        assert!(wait > 55.0, "backs off: {wait}");
    }
    let (result,): (String,) =
        sqlx::query_as("select test_result::text from image_builds where id = $1")
            .bind(build)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(result, "pending", "still within the budget");
    server.abort();
}
