//! A parent's delete waits for, or fails with, a child that is not gone yet (ARC-08).

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use super::*;

/// The parent kind: counts its provider deletes.
struct Parent(Arc<AtomicU32>);

#[async_trait::async_trait]
impl Provider for Parent {
    fn kind(&self) -> &str {
        "fake"
    }
    async fn reconcile(&self, _resource: &mut EngineResource) -> Step {
        Step::Done
    }
    async fn delete(&self, _resource: &mut EngineResource) -> Step {
        self.0.fetch_add(1, Ordering::SeqCst);
        Step::Done
    }
}

/// The child kind: its first delete answers `first`, later ones `Done`.
struct Child {
    calls: Arc<AtomicU32>,
    first: Step,
}

#[async_trait::async_trait]
impl Provider for Child {
    fn kind(&self) -> &str {
        "fakechild"
    }
    async fn reconcile(&self, _resource: &mut EngineResource) -> Step {
        panic!("a child that is being deleted is never reconciled");
    }
    async fn delete(&self, _resource: &mut EngineResource) -> Step {
        match self.calls.fetch_add(1, Ordering::SeqCst) {
            0 => self.first.clone(),
            _ => Step::Done,
        }
    }
}

/// A deleting parent with one live child, and a reconciler for both kinds.
async fn setup(
    pool: &sqlx::PgPool,
    first: Step,
) -> (Uuid, Uuid, Reconciler, Arc<AtomicU32>, Arc<AtomicU32>) {
    let parent = insert_resource(pool, "fake", 1, 1, Some(now())).await;
    let child = insert_resource(pool, "fakechild", 1, 1, None).await;
    sqlx::query("update resources set parent_id = $1 where id = $2")
        .bind(parent)
        .bind(child)
        .execute(pool)
        .await
        .expect("link child");
    let parent_calls = Arc::new(AtomicU32::new(0));
    let child_calls = Arc::new(AtomicU32::new(0));
    let mut registry = Registry::new();
    registry.register(Box::new(Parent(parent_calls.clone())));
    registry.register(Box::new(Child {
        calls: child_calls.clone(),
        first,
    }));
    let reconciler = Reconciler::new(pool.clone(), Queue::new(pool), registry);
    (parent, child, reconciler, parent_calls, child_calls)
}

async fn exists(pool: &sqlx::PgPool, id: Uuid) -> bool {
    sqlx::query_scalar("select exists(select 1 from resources where id = $1)")
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("check resource")
}

#[tokio::test]
async fn parent_delete_waits_while_a_child_waits() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let (parent, child, reconciler, parent_calls, child_calls) =
        setup(pool, Step::Wait(StdDuration::from_secs(5), None)).await;

    // The child waits: the parent's provider is not called, its row stays,
    // and it waits too, with a job of its own to look again.
    let outcome = reconciler.reconcile_resource(parent).await.expect("first");
    assert!(matches!(outcome, ReconcileOutcome::Waiting { .. }));
    assert_eq!(parent_calls.load(Ordering::SeqCst), 0);
    assert!(exists(pool, parent).await && exists(pool, child).await);
    let parent_jobs: i64 = sqlx::query_scalar("select count(*) from jobs where resource_id = $1")
        .bind(parent)
        .fetch_one(pool)
        .await
        .expect("count parent jobs");
    assert_eq!(parent_jobs, 1, "the parent looks again");
    // The child's marker is durable, so its own wait job deletes it.
    assert!(read_resource(pool, child).await.deleting_at.is_some());

    // Again: the child's own job owns its delete, so the parent leaves it
    // alone and still waits.
    let outcome = reconciler.reconcile_resource(parent).await.expect("second");
    assert!(matches!(outcome, ReconcileOutcome::Waiting { .. }));
    assert_eq!(child_calls.load(Ordering::SeqCst), 1);
    assert_eq!(parent_calls.load(Ordering::SeqCst), 0);

    // The child's job finishes its delete; then the parent goes.
    let outcome = reconciler.reconcile_resource(child).await.expect("child");
    assert_eq!(outcome, ReconcileOutcome::Deleting);
    assert!(!exists(pool, child).await);
    let outcome = reconciler.reconcile_resource(parent).await.expect("third");
    assert_eq!(outcome, ReconcileOutcome::Deleting);
    assert_eq!(parent_calls.load(Ordering::SeqCst), 1);
    assert!(!exists(pool, parent).await);
}

#[tokio::test]
async fn parent_delete_fails_when_a_child_fails() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let (parent, child, reconciler, parent_calls, _) =
        setup(pool, Step::Error("boom".to_owned())).await;

    let outcome = reconciler.reconcile_resource(parent).await.expect("run");
    let ReconcileOutcome::Errored { reason } = outcome else {
        panic!("the parent fails with its child: {outcome:?}");
    };
    assert!(reason.contains("boom"), "{reason}");
    assert_eq!(parent_calls.load(Ordering::SeqCst), 0);
    assert!(exists(pool, parent).await && exists(pool, child).await);
    // A deleting resource keeps its phase; the reason says why it stays.
    let stuck = read_resource(pool, parent).await;
    assert!(stuck.error_reason.is_some_and(|r| r.contains("boom")));
}

/// A job for the child, due `run_after_sql` from now, optionally leased.
async fn child_job(pool: &sqlx::PgPool, child: Uuid, leased: bool) {
    sqlx::query(
        "insert into jobs (job_type, dedupe_key, resource_id, run_after, lease_owner, lease_expires_at)
         values ('reconcile', $2, $1, now() + interval '1 hour',
                 case when $3 then 'worker' end,
                 case when $3 then now() + interval '10 minutes' end)",
    )
    .bind(child)
    .bind(format!("reconcile:{child}"))
    .bind(leased)
    .execute(pool)
    .await
    .expect("insert child job");
}

async fn child_run_after_is_past(pool: &sqlx::PgPool, child: Uuid) -> bool {
    sqlx::query_scalar("select run_after <= clock_timestamp() from jobs where resource_id = $1")
        .bind(child)
        .fetch_one(pool)
        .await
        .expect("read child job")
}

#[tokio::test]
async fn a_child_waiting_far_ahead_is_pulled_forward_on_parent_delete() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let (parent, child, reconciler, _, _) = setup(pool, Step::Done).await;
    child_job(pool, child, false).await;

    let outcome = reconciler.reconcile_resource(parent).await.expect("run");
    let ReconcileOutcome::Waiting { run_after } = outcome else {
        panic!("the parent waits for its child: {outcome:?}");
    };
    assert!(child_run_after_is_past(pool, child).await);
    let ahead = run_after - OffsetDateTime::now_utc();
    assert!(
        ahead <= TimeDuration::seconds(6),
        "polls again soon: {ahead}"
    );

    // Running it again changes nothing.
    reconciler.reconcile_resource(parent).await.expect("again");
    assert!(child_run_after_is_past(pool, child).await);
}

#[tokio::test]
async fn a_leased_child_job_is_not_touched() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let (parent, child, reconciler, _, _) = setup(pool, Step::Done).await;
    child_job(pool, child, true).await;

    reconciler.reconcile_resource(parent).await.expect("run");
    assert!(!child_run_after_is_past(pool, child).await);
}
