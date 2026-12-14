//! Reconciler tests: settling errors, exhausted and dead jobs, lease renewal.

use super::*;

/// Crash point: the run ended in `Step::Error` and committed, the worker
/// died before `settle`. The re-run (after the lease runs out) neither
/// calls the provider nor opens a second operation, and doing it again
/// changes nothing.
#[tokio::test]
async fn an_error_run_that_dies_before_settle_is_not_run_again() {
    use std::sync::atomic::Ordering;
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    for with_operation in [true, false] {
        let id = insert_resource(pool, "fake", 1, 0, None).await;
        let op = api_operation(pool, id, "create", 1).await;
        if with_operation {
            api_request(pool, id, op).await;
        } else {
            // The reconciler makes its own operation for a plain job.
            sqlx::query("update operations set action = 'reconcile' where id = $1")
                .bind(op)
                .execute(pool)
                .await
                .expect("action");
            let enqueue = NewJob::new("reconcile", format!("reconcile:{id}")).for_resource(id);
            Queue::new(pool).enqueue(&enqueue).await.expect("enqueue");
        }
        let (provider, calls) = scripted(Step::Error("boom".to_owned()));
        let reconciler = Reconciler::new(pool.clone(), Queue::new(pool), registry_of(provider));

        // The first attempt: runs to the end, then the worker dies.
        let worker = WorkerId::generate();
        let job = reconciler
            .queue()
            .claim(&worker, LEASE)
            .await
            .expect("claim")
            .expect("job");
        let run = reconciler
            .run_renewing(&job, &worker, id)
            .await
            .expect("run");
        assert!(matches!(run.outcome, ReconcileOutcome::Errored { .. }));
        sqlx::query("update jobs set lease_expires_at = now() - interval '1 second'")
            .execute(pool)
            .await
            .expect("expire");

        // Every later delivery gives the same answer, once.
        let operations_before = operation_count(pool).await;
        let outcome = reconciler.run_once().await.expect("run").expect("rerun");
        assert_eq!(
            outcome,
            ReconcileOutcome::Errored {
                reason: "boom".to_owned()
            }
        );
        assert!(reconciler.run_once().await.expect("run").is_none());
        assert_eq!(calls.load(Ordering::SeqCst), 1, "the provider ran once");
        assert_eq!(operation_count(pool).await, operations_before);
        assert_eq!(op_status(pool, op).await.0, "failed");
        assert_eq!(step_names(pool, op).await, ["reconcile"]);
        assert_eq!(read_resource(pool, id).await.phase, Phase::Error);
        assert_eq!(job_count(pool).await, 0);
        sqlx::query("delete from resources where id = $1")
            .bind(id)
            .execute(pool)
            .await
            .expect("clean");
        sqlx::query("delete from operations")
            .execute(pool)
            .await
            .expect("clean operations");
    }
}

/// A new write after an error is reconciled: the failed operation does not
/// hold back the job of the next operation.
#[tokio::test]
async fn a_new_operation_after_an_error_runs_the_provider_again() {
    use std::sync::atomic::Ordering;
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let id = insert_resource(pool, "fake", 1, 0, None).await;
    let first = api_operation(pool, id, "create", 1).await;
    api_request(pool, id, first).await;
    let (provider, calls) = scripted(Step::Error("boom".to_owned()));
    let reconciler = Reconciler::new(pool.clone(), Queue::new(pool), registry_of(provider));
    reconciler.run_once().await.expect("run").expect("job");

    let retry = api_operation(pool, id, "update", 1).await;
    api_request(pool, id, retry).await;
    reconciler.run_once().await.expect("run").expect("job");
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(op_status(pool, retry).await.0, "failed");
}

/// The retry budget is spent: settle deletes the job, fails the operation
/// and moves the resource to `error` in one transaction; a second settle
/// changes nothing.
#[tokio::test]
async fn settling_an_exhausted_job_fails_operation_and_resource_atomically() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let id = insert_resource(pool, "fake", 1, 0, None).await;
    let op = api_operation(pool, id, "create", 1).await;
    api_request(pool, id, op).await;
    let queue = Queue::new(pool);
    let policy = RetryPolicy::default();
    sqlx::query("update jobs set attempts = $1")
        .bind(policy.max_attempts() - 1)
        .execute(pool)
        .await
        .expect("attempts");
    let worker = WorkerId::generate();
    let job = queue
        .claim(&worker, LEASE)
        .await
        .expect("claim")
        .expect("job");

    for _ in 0..2 {
        queue
            .settle(&job, &worker, Settle::Failed("it broke"), &policy)
            .await
            .expect("settle");
        assert_eq!(
            op_status(pool, op).await,
            ("failed".to_owned(), Some("it broke".to_owned()))
        );
        let r = read_resource(pool, id).await;
        assert_eq!(r.phase, Phase::Error);
        assert_eq!(r.error_reason.as_deref(), Some("it broke"));
        assert_eq!(job_count(pool).await, 0);
    }
}

/// A job with no operation id, out of retries, fails the open operation
/// the reconciler made for it.
#[tokio::test]
async fn an_exhausted_job_without_an_operation_fails_the_resources_operation() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let id = insert_resource(pool, "vpc", 1, 0, None).await;
    let op = api_operation(pool, id, "reconcile", 1).await;
    sqlx::query("update operations set status = 'running' where id = $1")
        .bind(op)
        .execute(pool)
        .await
        .expect("running");
    let reconciler = Reconciler::new(pool.clone(), Queue::new(pool), Registry::new());
    reconciler
        .queue()
        .enqueue(&NewJob::new("reconcile", format!("reconcile:{id}")).for_resource(id))
        .await
        .expect("enqueue");
    for _ in 0..RetryPolicy::default().max_attempts() {
        make_all_due(pool).await;
        reconciler.run_once().await.expect_err("no provider");
    }
    assert_eq!(op_status(pool, op).await.0, "failed");
    assert_eq!(read_resource(pool, id).await.phase, Phase::Error);
    assert_eq!(job_count(pool).await, 0);
}

/// A job whose worker keeps dying is dead-lettered by the reaper that
/// `run_once` runs; its operation fails and the resource moves to `error`.
#[tokio::test]
async fn a_dead_lettered_job_fails_its_operation() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let id = insert_resource(pool, "fake", 1, 0, None).await;
    let op = api_operation(pool, id, "create", 1).await;
    api_request(pool, id, op).await;
    let reconciler = Reconciler::new(
        pool.clone(),
        Queue::new(pool),
        registry_of(IdempotentProvider),
    );
    // Nine reaps behind it; the tenth lease runs out too.
    sqlx::query(
        "update jobs set attempts = 9, lease_owner = 'dead-worker',
             lease_expires_at = now() - interval '1 second'",
    )
    .execute(pool)
    .await
    .expect("dead worker");

    for _ in 0..2 {
        assert!(reconciler.run_once().await.expect("run").is_none());
        assert_eq!(job_count(pool).await, 0, "dead-lettered");
        assert_eq!(op_status(pool, op).await.0, "failed");
        assert_eq!(read_resource(pool, id).await.phase, Phase::Error);
    }
}

/// A running job keeps its renewed lease past the original deadline.
#[tokio::test]
async fn a_running_job_keeps_its_lease_and_is_not_reaped() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};

    const INITIAL_LEASE: StdDuration = StdDuration::from_hours(1);
    const RENEWED_LEASE: StdDuration = StdDuration::from_hours(2);

    struct LeaseCheckingProvider {
        pool: PgPool,
        calls: Arc<AtomicU32>,
    }

    #[async_trait::async_trait]
    impl Provider for LeaseCheckingProvider {
        fn kind(&self) -> &str {
            "fake"
        }

        async fn reconcile(&self, _resource: &mut EngineResource) -> Step {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let (job, owner): (Uuid, String) = sqlx::query_as("select id, lease_owner from jobs")
                .fetch_one(&self.pool)
                .await
                .expect("claimed job");
            let worker = WorkerId::new(owner).expect("worker");
            let queue = Queue::new(&self.pool);
            assert!(
                queue
                    .renew(job, &worker, RENEWED_LEASE)
                    .await
                    .expect("renew")
            );

            // Simulate 90 minutes passing: the original lease would have
            // expired, and the renewed lease should still protect the job.
            sqlx::query("update jobs set lease_expires_at = lease_expires_at - interval '90 minutes' where id = $1")
                .bind(job)
                .execute(&self.pool)
                .await
                .expect("advance past the original deadline");
            assert_eq!(
                queue.reap_expired().await.expect("reap"),
                0,
                "the lease never ran out"
            );
            let owner: String = sqlx::query_scalar("select lease_owner from jobs where id = $1")
                .bind(job)
                .fetch_one(&self.pool)
                .await
                .expect("job still leased");
            assert_eq!(owner, worker.as_str());
            Step::Done
        }

        async fn delete(&self, _resource: &mut EngineResource) -> Step {
            unreachable!("only reconciliation is requested")
        }
    }

    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let id = insert_resource(pool, "fake", 1, 0, None).await;
    let op = api_operation(pool, id, "create", 1).await;
    api_request(pool, id, op).await;
    let calls = Arc::new(AtomicU32::new(0));
    let provider = LeaseCheckingProvider {
        pool: pool.clone(),
        calls: calls.clone(),
    };
    let reconciler = Reconciler::new(pool.clone(), Queue::new(pool), registry_of(provider))
        .with_lease(INITIAL_LEASE);

    let outcome = reconciler.run_once().await.expect("run").expect("job");
    assert_eq!(outcome, ReconcileOutcome::Current);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(op_status(pool, op).await.0, "succeeded");
    assert_eq!(job_count(pool).await, 0);
}

/// A wait job that names an operation a later run already finished uses
/// the resource's open operation instead of starting a new one.
#[tokio::test]
async fn a_wait_job_with_a_swept_operation_continues_the_open_one() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let id = insert_resource(pool, "fake", 2, 0, None).await;
    let swept = api_operation(pool, id, "reconcile", 1).await;
    sqlx::query("update operations set status = 'succeeded', finished_at = now() where id = $1")
        .bind(swept)
        .execute(pool)
        .await
        .expect("sweep");
    let open = api_operation(pool, id, "reconcile", 2).await;
    sqlx::query("update operations set status = 'waiting' where id = $1")
        .bind(open)
        .execute(pool)
        .await
        .expect("waiting");
    let reconciler = Reconciler::new(
        pool.clone(),
        Queue::new(pool),
        registry_of(IdempotentProvider),
    );
    let wait_job = NewJob::new("reconcile", format!("reconcile:wait:{id}:{swept}:0:1"))
        .for_resource(id)
        .for_operation(swept);
    reconciler
        .queue()
        .enqueue(&wait_job)
        .await
        .expect("enqueue");

    reconciler.run_once().await.expect("run").expect("job");
    assert_eq!(operation_count(pool).await, 2, "no third operation");
    assert_eq!(op_status(pool, open).await.0, "succeeded");
    assert_eq!(step_names(pool, open).await, ["place", "clone", "ready"]);
    assert_eq!(op_status(pool, swept).await.0, "succeeded");
}
