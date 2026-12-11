//! Reconciler tests: provider steps, waits, errors, delete order, missing provider.

use super::*;

#[tokio::test]
async fn recorded_step_duration_includes_provider_execution() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let id = insert_resource(pool, "fake", 1, 0, None).await;
    let (mut provider, _) = scripted(Step::Done);
    provider.sleep = StdDuration::from_millis(250);
    let mut registry = Registry::new();
    registry.register(Box::new(provider));
    let reconciler = Reconciler::new(pool.clone(), Queue::new(pool), registry);

    reconciler.reconcile_resource(id).await.expect("reconcile");

    let (started_at, finished_at): (OffsetDateTime, OffsetDateTime) = sqlx::query_as(
        "select started_at, finished_at from operation_steps
         where operation_id = (select id from operations where resource_id = $1) and name = 'ready'",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .expect("read ready step");
    let elapsed = finished_at - started_at;
    assert!(
        elapsed >= time::Duration::milliseconds(250),
        "recorded step duration {elapsed} must include the provider's 250 ms delay"
    );
}

#[tokio::test]
async fn idempotent_provider_runs_steps_once_each() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let id = insert_resource(pool, "fake", 2, 0, None).await;

    let registry = {
        let mut r = Registry::new();
        r.register(Box::new(IdempotentProvider));
        r
    };
    let reconciler = Reconciler::new(pool.clone(), Queue::new(pool), registry);

    let outcome = reconciler.reconcile_resource(id).await.expect("reconcile");
    match outcome {
        ReconcileOutcome::Current => {}
        other => panic!("expected Current, got {other:?}"),
    }

    let r = read_resource(pool, id).await;
    assert!(r.is_current(), "observed_generation must catch up");
    assert_eq!(r.phase, Phase::Ready);
    assert_eq!(r.error_reason, None);
    assert_eq!(r.error_hint, None);

    // Conditions recorded.
    let ready = r.condition(&ConditionType::Ready).unwrap();
    assert_eq!(ready.status, ConditionStatus::True);
    let placed = r.condition(&ConditionType::Placed).unwrap();
    assert_eq!(placed.status, ConditionStatus::True);

    // Steps recorded in operation_steps.
    let (count,): (i64,) = sqlx::query_as("select count(*) from operation_steps")
        .fetch_one(pool)
        .await
        .expect("count steps");
    assert_eq!(count, 3, "place, clone, ready steps");

    // Running again is a no-op (idempotent).
    let before = r.clone();
    let outcome = reconciler
        .reconcile_resource(id)
        .await
        .expect("reconcile again");
    assert!(matches!(outcome, ReconcileOutcome::Current));
    let after = read_resource(pool, id).await;
    assert_eq!(after, before, "second run changes nothing (ARC-03)");
}

#[tokio::test]
async fn quorum_loss_pauses_the_job_and_it_resumes_on_its_own() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};

    struct Counting(Arc<AtomicU32>);
    #[async_trait::async_trait]
    impl Provider for Counting {
        fn kind(&self) -> &str {
            "fake"
        }
        async fn reconcile(&self, _resource: &mut EngineResource) -> Step {
            self.0.fetch_add(1, Ordering::SeqCst);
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
    let id = insert_resource(pool, "fake", 2, 0, None).await;
    let calls = Arc::new(AtomicU32::new(0));
    let gate = ClusterGate::new();
    let mut registry = Registry::new();
    registry.register(Box::new(Counting(calls.clone())));
    let reconciler =
        Reconciler::new(pool.clone(), Queue::new(pool), registry).with_gate(gate.clone());

    // No quorum: the job waits, the provider is never called, nothing fails.
    gate.set_quorate(false);
    for _ in 0..2 {
        let outcome = reconciler.reconcile_resource(id).await.expect("reconcile");
        assert!(matches!(outcome, ReconcileOutcome::Waiting { .. }));
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0, "no mutating step ran");
    let r = read_resource(pool, id).await;
    assert!(!r.is_current());
    assert_ne!(r.phase, Phase::Error);

    // Quorum is back: the same resource now reconciles.
    gate.set_quorate(true);
    let outcome = reconciler.reconcile_resource(id).await.expect("reconcile");
    assert!(matches!(outcome, ReconcileOutcome::Current));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(read_resource(pool, id).await.is_current());
}

#[tokio::test]
async fn wait_reschedules_a_future_job() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let id = insert_resource(pool, "fake", 2, 0, None).await;

    let mut registry = Registry::new();
    registry.register(Box::new(WaitProvider));
    let reconciler = Reconciler::new(pool.clone(), Queue::new(pool), registry);

    let outcome = reconciler.reconcile_resource(id).await.expect("reconcile");
    let ReconcileOutcome::Waiting { run_after } = outcome else {
        panic!("expected Waiting, got {outcome:?}");
    };
    assert!(
        run_after > OffsetDateTime::now_utc(),
        "run_after is in the future"
    );

    // A job was enqueued with run_after in the future.
    let (run_after_db,): (Option<OffsetDateTime>,) =
        sqlx::query_as("select run_after from jobs where resource_id = $1")
            .bind(id)
            .fetch_one(pool)
            .await
            .expect("read job");
    assert!(run_after_db.is_some(), "a job was re-queued");
    assert!(
        run_after_db.unwrap() > OffsetDateTime::now_utc(),
        "job run_after is in the future"
    );

    // Resource conditions: Ready condition observed at this generation.
    let r = read_resource(pool, id).await;
    assert!(r.is_current());
    assert_eq!(r.phase, Phase::Ready);
}

#[tokio::test]
async fn wait_dedupe_key_does_not_collide_with_in_flight_job() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let id = insert_resource(pool, "fake", 2, 0, None).await;

    let mut registry = Registry::new();
    registry.register(Box::new(WaitProvider));
    let reconciler = Reconciler::new(pool.clone(), Queue::new(pool), registry);

    // An in-flight reconcile job carries dedupe key `reconcile:{resource_id}`.
    let in_flight = NewJob::new("reconcile", format!("reconcile:{id}")).for_resource(id);
    let enqueued = reconciler
        .queue()
        .enqueue(&in_flight)
        .await
        .expect("enqueue");
    assert!(enqueued.created, "the in-flight job is created");

    // The provider returns Wait, so the reconciler re-queues a wait job.
    let outcome = reconciler.reconcile_resource(id).await.expect("reconcile");
    let ReconcileOutcome::Waiting { .. } = outcome else {
        panic!("expected Waiting, got {outcome:?}");
    };

    // The wait job got its own dedupe key `reconcile:wait:{id}:{op}` instead
    // of colliding with the in-flight `reconcile:{id}` job: both jobs live.
    let (count,): (i64,) = sqlx::query_as("select count(*) from jobs")
        .fetch_one(pool)
        .await
        .expect("count jobs");
    assert_eq!(count, 2, "in-flight job plus the wait job");

    // The pre-enqueued job survives untouched.
    let (key,): (String,) = sqlx::query_as("select dedupe_key from jobs where dedupe_key = $1")
        .bind(format!("reconcile:{id}"))
        .fetch_one(pool)
        .await
        .expect("read in-flight job");
    assert_eq!(key, format!("reconcile:{id}"));

    // The wait job has its own key.
    let (wait_count,): (i64,) =
        sqlx::query_as("select count(*) from jobs where dedupe_key like $1")
            .bind("reconcile:wait:%")
            .fetch_one(pool)
            .await
            .expect("count wait jobs");
    assert_eq!(wait_count, 1, "a wait job with its own dedupe key");
}

#[tokio::test]
async fn error_moves_resource_to_error_phase() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let id = insert_resource(pool, "fake", 2, 0, None).await;

    let mut registry = Registry::new();
    registry.register(Box::new(ErrorProvider));
    let reconciler = Reconciler::new(pool.clone(), Queue::new(pool), registry);

    let outcome = reconciler.reconcile_resource(id).await.expect("reconcile");
    let ReconcileOutcome::Errored { reason } = outcome else {
        panic!("expected Errored, got {outcome:?}");
    };
    assert_eq!(reason, "boom");

    let r = read_resource(pool, id).await;
    assert_eq!(r.phase, Phase::Error);
    assert_eq!(r.error_reason.as_deref(), Some("boom"));

    // A failed step was recorded.
    let (outcome,): (Option<String>,) = sqlx::query_as(
        "select outcome::text from operation_steps where operation_id in (select id from operations where resource_id = $1)",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .expect("read step");
    assert_eq!(outcome.as_deref(), Some("failed"));
}

#[tokio::test]
async fn delete_removes_owned_children_first() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let now = now();

    // Parent resource, marked for deletion.
    let parent_id = insert_resource(pool, "fake", 1, 1, Some(now)).await;
    // Two children.
    let child1 = insert_resource(pool, "fake", 1, 1, None).await;
    let child2 = insert_resource(pool, "fake", 1, 1, None).await;
    // Link children to parent.
    sqlx::query("update resources set parent_id = $1 where id = $2")
        .bind(parent_id)
        .bind(child1)
        .execute(pool)
        .await
        .expect("link child1");
    sqlx::query("update resources set parent_id = $1 where id = $2")
        .bind(parent_id)
        .bind(child2)
        .execute(pool)
        .await
        .expect("link child2");

    let mut registry = Registry::new();
    registry.register(Box::new(IdempotentProvider));
    let reconciler = Reconciler::new(pool.clone(), Queue::new(pool), registry);

    // Record the parent's name before deletion: deleting a resource nulls
    // `operations.resource_id` (ON DELETE SET NULL), so the delete
    // operation is identified afterwards by its copied `resource_name`.
    let (parent_name,): (String,) = sqlx::query_as("select name from resources where id = $1")
        .bind(parent_id)
        .fetch_one(pool)
        .await
        .expect("read parent name");

    let outcome = reconciler
        .reconcile_resource(parent_id)
        .await
        .expect("reconcile");
    assert!(matches!(outcome, ReconcileOutcome::Deleting));

    // Children gone first.
    for id in [child1, child2] {
        let exists: (bool,) =
            sqlx::query_as("select exists(select 1 from resources where id = $1)")
                .bind(id)
                .fetch_one(pool)
                .await
                .expect("check child");
        assert!(!exists.0, "child {id} removed");
    }
    // Parent gone too.
    let exists: (bool,) = sqlx::query_as("select exists(select 1 from resources where id = $1)")
        .bind(parent_id)
        .fetch_one(pool)
        .await
        .expect("check parent");
    assert!(!exists.0, "parent removed");

    // A delete operation with a delete step was recorded.
    // `operations.resource_id` is nulled when the resource row is deleted
    // (ON DELETE SET NULL), so identify the parent's operation by its
    // copied `resource_name`.
    let (op_count,): (i64,) = sqlx::query_as(
        "select count(*) from operations where resource_name = $1 and action = 'reconcile'",
    )
    .bind(&parent_name)
    .fetch_one(pool)
    .await
    .expect("count operations");
    assert_eq!(op_count, 1);
    let (step_count,): (i64,) = sqlx::query_as(
        "select count(*) from operation_steps os
             join operations o on os.operation_id = o.id
             where os.name = 'delete' and o.resource_name = $1",
    )
    .bind(&parent_name)
    .fetch_one(pool)
    .await
    .expect("count delete steps");
    assert_eq!(step_count, 1);
}

#[tokio::test]
async fn missing_provider_is_an_error() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let id = insert_resource(pool, "vpc", 2, 0, None).await;

    let reconciler = Reconciler::new(pool.clone(), Queue::new(pool), Registry::new());
    let err = reconciler
        .reconcile_resource(id)
        .await
        .expect_err("no provider");
    assert!(matches!(err, Error::ProviderNotRegistered(_)));
}
