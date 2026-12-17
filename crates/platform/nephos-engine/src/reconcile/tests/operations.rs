//! Reconciler tests: adopting and continuing the API operation.

use super::*;

#[tokio::test]
async fn api_operation_is_adopted_and_succeeds() {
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
    let outcome = reconciler.run_once().await.expect("run").expect("a job");
    assert_eq!(outcome, ReconcileOutcome::Current);

    assert_eq!(op_status(pool, op).await.0, "succeeded");
    let (finished,): (Option<OffsetDateTime>,) =
        sqlx::query_as("select finished_at from operations where id = $1")
            .bind(op)
            .fetch_one(pool)
            .await
            .expect("finished_at");
    assert!(finished.is_some());
    assert_eq!(step_names(pool, op).await, ["place", "clone", "ready"]);
    assert_eq!(operation_count(pool).await, 1, "no second operation");
    assert!(read_resource(pool, id).await.is_current());
    let jobs: (i64,) = sqlx::query_as("select count(*) from jobs")
        .fetch_one(pool)
        .await
        .expect("jobs");
    assert_eq!(jobs.0, 0, "the job is done");
}

#[tokio::test]
async fn api_operation_fails_with_the_reason() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let id = insert_resource(pool, "fake", 1, 0, None).await;
    let op = api_operation(pool, id, "create", 1).await;
    api_request(pool, id, op).await;

    let reconciler = Reconciler::new(pool.clone(), Queue::new(pool), registry_of(ErrorProvider));
    let outcome = reconciler.run_once().await.expect("run").expect("a job");
    assert!(matches!(outcome, ReconcileOutcome::Errored { .. }));
    assert_eq!(
        op_status(pool, op).await,
        ("failed".to_owned(), Some("boom".to_owned()))
    );
    assert_eq!(step_names(pool, op).await, ["reconcile"]);
    assert_eq!(operation_count(pool).await, 1);
}

#[tokio::test]
async fn a_job_without_an_operation_still_gets_one() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let id = insert_resource(pool, "fake", 1, 0, None).await;
    let reconciler = Reconciler::new(
        pool.clone(),
        Queue::new(pool),
        registry_of(IdempotentProvider),
    );
    reconciler
        .queue()
        .enqueue(&NewJob::new("reconcile", format!("reconcile:{id}")).for_resource(id))
        .await
        .expect("enqueue");
    reconciler.run_once().await.expect("run").expect("a job");
    assert_eq!(operation_count(pool).await, 1);
    let (status, action): (String, String) =
        sqlx::query_as("select status::text, action from operations")
            .fetch_one(pool)
            .await
            .expect("operation");
    assert_eq!(
        (status.as_str(), action.as_str()),
        ("succeeded", "reconcile")
    );
}

/// A re-run of a job whose first run stopped midway (crash after step 0)
/// continues the same operation: no second operation, no repeated step.
#[tokio::test]
async fn a_rerun_continues_the_same_operation_without_duplicate_steps() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let id = insert_resource(pool, "fake", 1, 0, None).await;
    let op = api_operation(pool, id, "create", 1).await;

    // What the first run left durable: `place` recorded, Placed observed.
    sqlx::query("update operations set status = 'running' where id = $1")
        .bind(op)
        .execute(pool)
        .await
        .expect("running");
    sqlx::query(
        "insert into operation_steps (operation_id, seq, name, started_at, finished_at, outcome)
         values ($1, 0, 'place', now(), now(), 'ok')",
    )
    .bind(op)
    .execute(pool)
    .await
    .expect("step");
    sqlx::query(
        "insert into resource_conditions (resource_id, type, status, observed_generation, last_transition_at)
         values ($1, 'Placed', 'true', 1, now())",
    )
    .bind(id)
    .execute(pool)
    .await
    .expect("condition");

    let reconciler = Reconciler::new(
        pool.clone(),
        Queue::new(pool),
        registry_of(IdempotentProvider),
    );
    // The retry runs once, then again (a second delivery of the same job).
    for _ in 0..2 {
        api_request(pool, id, op).await;
        reconciler.run_once().await.expect("run").expect("a job");
    }

    assert_eq!(operation_count(pool).await, 1);
    assert_eq!(op_status(pool, op).await.0, "succeeded");
    assert_eq!(step_names(pool, op).await, ["place", "clone", "ready"]);
}

/// `Wait` resumes on the same operation, and each wait queues one job.
#[tokio::test]
async fn a_wait_resumes_the_same_operation() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let id = insert_resource(pool, "fake", 1, 0, None).await;
    let op = api_operation(pool, id, "create", 1).await;
    api_request(pool, id, op).await;

    /// Waits once (without observing), then is done.
    struct WaitThenDone;
    #[async_trait::async_trait]
    impl Provider for WaitThenDone {
        fn kind(&self) -> &str {
            "fake"
        }
        async fn reconcile(&self, resource: &mut EngineResource) -> Step {
            if resource.condition(&ConditionType::Placed).is_none() {
                resource.set_condition(Condition::new(
                    ConditionType::Placed,
                    ConditionStatus::True,
                    resource.generation,
                    now(),
                ));
                return Step::Wait(StdDuration::from_secs(30), None);
            }
            Step::Done
        }
        async fn delete(&self, _resource: &mut EngineResource) -> Step {
            Step::Done
        }
    }
    let reconciler = Reconciler::new(pool.clone(), Queue::new(pool), registry_of(WaitThenDone));
    let outcome = reconciler.run_once().await.expect("run").expect("a job");
    assert!(matches!(outcome, ReconcileOutcome::Waiting { .. }));
    assert_eq!(op_status(pool, op).await.0, "waiting");
    assert!(
        reconciler.run_once().await.expect("run").is_none(),
        "the wait job is not due yet"
    );

    sqlx::query("update jobs set run_after = now()")
        .execute(pool)
        .await
        .expect("make due");
    let outcome = reconciler.run_once().await.expect("run").expect("a job");
    assert_eq!(outcome, ReconcileOutcome::Current);
    assert_eq!(op_status(pool, op).await.0, "succeeded");
    assert_eq!(step_names(pool, op).await, ["wait", "ready"]);
    assert_eq!(operation_count(pool).await, 1);
}
