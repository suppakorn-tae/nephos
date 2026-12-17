//! Reconciler tests: wait collapsing, read-only delete, lost lease, step limits.

use super::*;

/// A provider that waits forever grows one step, not one per cycle, and
/// queues exactly one wait job per cycle.
#[tokio::test]
async fn repeated_waits_collapse_into_one_step() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let id = insert_resource(pool, "fake", 1, 0, None).await;
    let op = api_operation(pool, id, "create", 1).await;
    api_request(pool, id, op).await;
    let (provider, _calls) = scripted(Step::Wait(StdDuration::from_secs(30), None));
    let reconciler = Reconciler::new(pool.clone(), Queue::new(pool), registry_of(provider));

    for cycle in 1..=5 {
        make_all_due(pool).await;
        let outcome = reconciler.run_once().await.expect("run").expect("job");
        assert!(matches!(outcome, ReconcileOutcome::Waiting { .. }));
        assert_eq!(step_names(pool, op).await, ["wait"], "cycle {cycle}");
        assert_eq!(job_count(pool).await, 1, "one wait job queued");
    }
    let (count, reason): (i64, String) = sqlx::query_as(
        "select (detail->>'count')::bigint, detail->>'reason' from operation_steps
         where operation_id = $1",
    )
    .bind(op)
    .fetch_one(pool)
    .await
    .expect("detail");
    assert_eq!((count, reason.as_str()), (5, PROVIDER_WAIT_REASON));
    assert_eq!(operation_count(pool).await, 1);
    assert_eq!(op_status(pool, op).await.0, "waiting");
}

/// A different reason, or a step in between, starts a new `wait` step.
#[tokio::test]
async fn a_wait_for_another_reason_is_a_new_step() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let id = insert_resource(pool, "fake", 1, 0, None).await;
    let gate = ClusterGate::new();
    let (provider, _calls) = scripted(Step::Wait(StdDuration::from_secs(30), None));
    let reconciler = Reconciler::new(pool.clone(), Queue::new(pool), registry_of(provider))
        .with_gate(gate.clone());

    reconciler.reconcile_resource(id).await.expect("wait");
    gate.set_quorate(false);
    for _ in 0..3 {
        reconciler.reconcile_resource(id).await.expect("read-only");
    }
    let (op,): (Uuid,) = sqlx::query_as("select id from operations")
        .fetch_one(pool)
        .await
        .expect("operation");
    assert_eq!(step_names(pool, op).await, ["wait", "wait"]);
    let (count,): (i64,) = sqlx::query_as(
        "select (detail->>'count')::bigint from operation_steps
         where operation_id = $1 and seq = 1",
    )
    .bind(op)
    .fetch_one(pool)
    .await
    .expect("count");
    assert_eq!(count, 3);
}

/// The gate also holds the DB-only delete; it runs once quorum is back.
#[tokio::test]
async fn a_delete_waits_while_read_only_and_runs_after_quorum_returns() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let id = insert_resource(pool, "fake", 1, 1, Some(now())).await;
    let gate = ClusterGate::new();
    let reconciler = Reconciler::new(
        pool.clone(),
        Queue::new(pool),
        registry_of(IdempotentProvider),
    )
    .with_gate(gate.clone());

    gate.set_quorate(false);
    for _ in 0..2 {
        let outcome = reconciler.reconcile_resource(id).await.expect("reconcile");
        assert!(matches!(outcome, ReconcileOutcome::Waiting { .. }));
        let (exists,): (bool,) =
            sqlx::query_as("select exists(select 1 from resources where id = $1)")
                .bind(id)
                .fetch_one(pool)
                .await
                .expect("exists");
        assert!(exists, "not deleted while read-only");
    }

    gate.set_quorate(true);
    let outcome = reconciler.reconcile_resource(id).await.expect("reconcile");
    assert_eq!(outcome, ReconcileOutcome::Deleting);
    let (exists,): (bool,) = sqlx::query_as("select exists(select 1 from resources where id = $1)")
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("exists");
    assert!(!exists, "deleted after quorum returned");
}

/// The lease is taken over while the provider works: the run stops at once,
/// writes nothing more, and the job is left to its new owner.
#[tokio::test]
async fn a_run_stops_when_its_lease_is_lost() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// First call: one quick step. Second call: works for 3 s.
    struct SlowSecondStep(Arc<AtomicU32>);
    #[async_trait::async_trait]
    impl Provider for SlowSecondStep {
        fn kind(&self) -> &str {
            "fake"
        }
        async fn reconcile(&self, resource: &mut EngineResource) -> Step {
            if self.0.fetch_add(1, Ordering::SeqCst) == 0 {
                return Step::Progress {
                    name: "first",
                    outcome: StepOutcome::Ok,
                };
            }
            tokio::time::sleep(StdDuration::from_secs(3)).await;
            resource.mark_observed();
            Step::Done
        }
        async fn delete(&self, _resource: &mut EngineResource) -> Step {
            Step::Done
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
    let reconciler = Reconciler::new(
        pool.clone(),
        Queue::new(pool),
        registry_of(SlowSecondStep(calls.clone())),
    )
    .with_lease(StdDuration::from_millis(300));

    let thief = {
        let pool = pool.clone();
        tokio::spawn(async move {
            tokio::time::sleep(StdDuration::from_millis(150)).await;
            sqlx::query("update jobs set lease_owner = 'other'")
                .execute(&pool)
                .await
                .expect("steal");
        })
    };
    let started = std::time::Instant::now();
    let err = reconciler.run_once().await.expect_err("lease lost");
    thief.await.expect("thief");
    assert!(matches!(err, Error::LeaseLost(_)), "{err}");
    assert!(
        started.elapsed() < StdDuration::from_secs(2),
        "stopped early"
    );

    // Later, nothing more is written by the stopped run.
    tokio::time::sleep(StdDuration::from_millis(500)).await;
    assert_eq!(step_names(pool, op).await, ["first"]);
    assert_eq!(op_status(pool, op).await.0, "running");
    assert!(!read_resource(pool, id).await.is_current());
    let (owner,): (Option<String>,) = sqlx::query_as("select lease_owner from jobs")
        .fetch_one(pool)
        .await
        .expect("job");
    assert_eq!(owner.as_deref(), Some("other"), "not settled by the loser");
}

#[tokio::test]
async fn a_step_number_beyond_smallint_is_refused() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let mut conn = db.pool().acquire().await.expect("conn");
    let t = now();
    let err = insert_step(
        &mut conn,
        Uuid::now_v7(),
        u32::from(u16::MAX),
        "x",
        t,
        t,
        StepOutcome::Ok,
    )
    .await
    .expect_err("seq too large");
    assert!(matches!(err, Error::TooManySteps(_)));
    let err = insert_step(&mut conn, Uuid::now_v7(), 32768, "x", t, t, StepOutcome::Ok)
        .await
        .expect_err("seq too large");
    assert!(matches!(err, Error::TooManySteps(_)));
}

/// Another job type on a resource, without an operation id, must not fail
/// the resource's reconcile operation when its retries run out.
#[tokio::test]
async fn a_non_reconcile_job_does_not_sweep_the_resources_operations() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let id = insert_resource(pool, "fake", 1, 0, None).await;
    let op = api_operation(pool, id, "reconcile", 1).await;
    sqlx::query("update operations set status = 'running' where id = $1")
        .bind(op)
        .execute(pool)
        .await
        .expect("running");
    let queue = Queue::new(pool);
    queue
        .enqueue(&NewJob::new("other", format!("other:{id}")).for_resource(id))
        .await
        .expect("enqueue");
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
    let outcome = queue
        .fail(job.id, &worker, "broke", &policy)
        .await
        .expect("fail");
    assert!(matches!(outcome, FailOutcome::Exhausted { .. }));
    assert_eq!(job_count(pool).await, 0);
    assert_eq!(op_status(pool, op).await.0, "running");
    assert_ne!(read_resource(pool, id).await.phase, Phase::Error);
}
