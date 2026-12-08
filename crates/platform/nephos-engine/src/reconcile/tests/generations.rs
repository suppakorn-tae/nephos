//! Reconciler tests: writes during a run, generations, replaced and exhausted operations.

use super::*;

/// The provider writes to the resource through the API's path while the
/// job is leased, as a user write landing during a run.
struct WritesDuringRun(sqlx::PgPool);

#[async_trait::async_trait]
impl Provider for WritesDuringRun {
    fn kind(&self) -> &str {
        "fake"
    }

    async fn reconcile(&self, resource: &mut EngineResource) -> Step {
        if resource.generation == 1 {
            let pool = self.0.clone();
            let op = api_operation(&pool, resource.id, "update", 2).await;
            sqlx::query("update resources set generation = 2, phase = 'updating' where id = $1")
                .bind(resource.id)
                .execute(&pool)
                .await
                .expect("bump generation");
            api_request(&pool, resource.id, op).await;
        }
        resource.mark_observed();
        resource.phase = Phase::Ready;
        Step::Done
    }

    async fn delete(&self, _resource: &mut EngineResource) -> Step {
        Step::Done
    }
}

#[tokio::test]
async fn a_write_during_a_run_is_reconciled_afterwards() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let id = insert_resource(pool, "fake", 1, 0, None).await;
    let first = api_operation(pool, id, "create", 1).await;
    api_request(pool, id, first).await;

    let reconciler = Reconciler::new(
        pool.clone(),
        Queue::new(pool),
        registry_of(WritesDuringRun(pool.clone())),
    );
    reconciler.run_once().await.expect("run").expect("a job");

    // Generation 1 is applied; generation 2 is not, and its job survived.
    let r = read_resource(pool, id).await;
    assert_eq!((r.generation, r.observed_generation), (2, 1));
    assert_eq!(r.phase, Phase::Updating, "the write's phase is kept");
    assert_eq!(op_status(pool, first).await.0, "succeeded");
    let (jobs, second): (i64, Option<Uuid>) = sqlx::query_as(
        "select count(*), max(operation_id::text)::uuid from jobs where resource_id = $1",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .expect("job");
    assert_eq!(jobs, 1, "the job was not deleted");
    let second = second.expect("the job carries the new operation");
    assert_eq!(op_status(pool, second).await.0, "queued");

    // It is due at once and the next run applies generation 2.
    reconciler.run_once().await.expect("run").expect("a job");
    let r = read_resource(pool, id).await;
    assert!(r.is_current());
    assert_eq!(r.phase, Phase::Ready);
    assert_eq!(op_status(pool, second).await.0, "succeeded");
    assert!(reconciler.run_once().await.expect("run").is_none());
}

/// Generation moved without the job noticing (a writer that does not use
/// `request_reconcile`): the generation compare still re-runs the job.
#[tokio::test]
async fn a_newer_generation_alone_keeps_the_job() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let id = insert_resource(pool, "fake", 1, 0, None).await;

    struct BumpsSilently(sqlx::PgPool);
    #[async_trait::async_trait]
    impl Provider for BumpsSilently {
        fn kind(&self) -> &str {
            "fake"
        }
        async fn reconcile(&self, resource: &mut EngineResource) -> Step {
            if resource.generation == 1 {
                let pool = self.0.clone();
                sqlx::query("update resources set generation = 2 where id = $1")
                    .bind(resource.id)
                    .execute(&pool)
                    .await
                    .expect("bump");
            }
            resource.mark_observed();
            Step::Done
        }
        async fn delete(&self, _resource: &mut EngineResource) -> Step {
            Step::Done
        }
    }
    let reconciler = Reconciler::new(
        pool.clone(),
        Queue::new(pool),
        registry_of(BumpsSilently(pool.clone())),
    );
    reconciler
        .queue()
        .enqueue(&NewJob::new("reconcile", format!("reconcile:{id}")).for_resource(id))
        .await
        .expect("enqueue");
    reconciler.run_once().await.expect("run").expect("a job");
    reconciler.run_once().await.expect("run").expect("rerun");
    assert!(read_resource(pool, id).await.is_current());
    assert!(reconciler.run_once().await.expect("run").is_none());
}

#[tokio::test]
async fn a_write_resets_the_backoff_of_a_queued_job() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let id = insert_resource(pool, "fake", 1, 0, None).await;
    let first = api_operation(pool, id, "create", 1).await;
    api_request(pool, id, first).await;

    // The job failed once and waits out a backoff.
    let queue = Queue::new(pool);
    let worker = WorkerId::generate();
    let job = queue
        .claim(&worker, LEASE)
        .await
        .expect("claim")
        .expect("job");
    let failed = queue
        .fail(job.id, &worker, "boom", &RetryPolicy::default())
        .await
        .expect("fail");
    assert!(matches!(failed, FailOutcome::Requeued { .. }));
    assert!(
        queue.claim(&worker, LEASE).await.expect("claim").is_none(),
        "in backoff"
    );

    // A user write does not wait: due now, fresh budget, newest operation.
    let second = api_operation(pool, id, "update", 2).await;
    api_request(pool, id, second).await;
    let (attempts, due, op, error): (i32, bool, Option<Uuid>, Option<String>) = sqlx::query_as(
        "select attempts, run_after <= clock_timestamp(), operation_id, last_error
             from jobs where resource_id = $1",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .expect("job");
    assert_eq!((attempts, due, op, error), (0, true, Some(second), None));
    assert!(queue.claim(&worker, LEASE).await.expect("claim").is_some());
}

/// The API's job carries only the newest operation; the one it replaced is
/// finished with it instead of staying `queued`.
#[tokio::test]
async fn a_replaced_operation_finishes_with_the_one_that_replaced_it() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let id = insert_resource(pool, "fake", 2, 0, None).await;
    let a = api_operation(pool, id, "create", 1).await;
    api_request(pool, id, a).await;
    let b = api_operation(pool, id, "update", 2).await;
    api_request(pool, id, b).await;

    let reconciler = Reconciler::new(
        pool.clone(),
        Queue::new(pool),
        registry_of(IdempotentProvider),
    );
    reconciler.run_once().await.expect("run").expect("a job");
    assert_eq!(op_status(pool, b).await.0, "succeeded");
    assert_eq!(op_status(pool, a).await.0, "succeeded");
    assert_eq!(operation_count(pool).await, 2);
}

#[tokio::test]
async fn a_delete_adopts_the_api_delete_operation() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let id = insert_resource(pool, "fake", 1, 1, Some(now())).await;
    let stale = api_operation(pool, id, "update", 1).await;
    let op = api_operation(pool, id, "delete", 1).await;
    api_request(pool, id, op).await;

    let reconciler = Reconciler::new(
        pool.clone(),
        Queue::new(pool),
        registry_of(IdempotentProvider),
    );
    let outcome = reconciler.run_once().await.expect("run").expect("a job");
    assert_eq!(outcome, ReconcileOutcome::Deleting);
    assert_eq!(op_status(pool, op).await.0, "succeeded");
    assert_eq!(step_names(pool, op).await, ["delete"]);
    assert_eq!(op_status(pool, stale).await.0, "cancelled");
    assert_eq!(operation_count(pool).await, 2, "no extra operation");
}

#[tokio::test]
async fn an_exhausted_job_fails_its_operation() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let id = insert_resource(pool, "vpc", 1, 0, None).await;
    let op = api_operation(pool, id, "create", 1).await;
    api_request(pool, id, op).await;

    // No provider registered: every attempt errors.
    let reconciler = Reconciler::new(pool.clone(), Queue::new(pool), Registry::new());
    let max = RetryPolicy::default().max_attempts();
    for _ in 0..max {
        sqlx::query("update jobs set run_after = now()")
            .execute(pool)
            .await
            .expect("due");
        reconciler.run_once().await.expect_err("no provider");
    }
    let (status, message) = op_status(pool, op).await;
    assert_eq!(status, "failed");
    assert!(message.is_some_and(|m| m.contains("no provider")));
    // The resource shows why nothing happens, and the job is gone.
    let r = read_resource(pool, id).await;
    assert_eq!(r.phase, Phase::Error);
    assert!(r.error_reason.is_some_and(|m| m.contains("no provider")));
    assert_eq!(job_count(pool).await, 0);
}
