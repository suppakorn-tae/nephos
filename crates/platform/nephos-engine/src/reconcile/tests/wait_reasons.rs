//! Reconciler tests: the provider's wait reason lands on the operation's wait step.

use super::*;
use std::ops::ControlFlow;

/// The reason text of the operation's only step.
async fn wait_reason(pool: &sqlx::PgPool, operation: Uuid) -> String {
    sqlx::query_scalar("select detail->>'reason' from operation_steps where operation_id = $1")
        .bind(operation)
        .fetch_one(pool)
        .await
        .expect("wait reason")
}

fn waiting(reason: Option<&str>) -> Step {
    Step::Wait(StdDuration::from_secs(30), reason.map(str::to_owned))
}

/// A provider wait with a reason shows that reason on the operation.
#[tokio::test]
async fn a_provider_wait_reason_is_recorded_on_the_operation() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let id = insert_resource(pool, "fake", 1, 0, None).await;
    let op = api_operation(pool, id, "create", 1).await;
    api_request(pool, id, op).await;
    let (provider, _calls) = scripted(waiting(Some("waiting for the VPC")));
    let reconciler = Reconciler::new(pool.clone(), Queue::new(pool), registry_of(provider));

    let outcome = reconciler.run_once().await.expect("run").expect("job");
    assert!(matches!(outcome, ReconcileOutcome::Waiting { .. }));
    assert_eq!(step_names(pool, op).await, ["wait"]);
    assert_eq!(wait_reason(pool, op).await, "waiting for the VPC");
}

/// A provider that gave no reason, or only blanks, gets the old constant.
#[tokio::test]
async fn a_wait_without_a_reason_keeps_the_provider_wait_constant() {
    for reason in [None, Some(""), Some("  ")] {
        let Some((_test, db)) = test_db().await else {
            return;
        };
        let pool = db.pool();
        let id = insert_resource(pool, "fake", 1, 0, None).await;
        let op = api_operation(pool, id, "create", 1).await;
        api_request(pool, id, op).await;
        let (provider, _calls) = scripted(waiting(reason));
        let reconciler = Reconciler::new(pool.clone(), Queue::new(pool), registry_of(provider));

        reconciler.run_once().await.expect("run").expect("job");
        assert_eq!(wait_reason(pool, op).await, PROVIDER_WAIT_REASON);
    }
}

/// A reason is cut to a bounded length before it is stored.
#[tokio::test]
async fn a_long_wait_reason_is_cut() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let id = insert_resource(pool, "fake", 1, 0, None).await;
    let op = api_operation(pool, id, "create", 1).await;
    api_request(pool, id, op).await;
    let long = "w".repeat(MAX_WAIT_REASON_CHARS + 50);
    let (provider, _calls) = scripted(waiting(Some(&long)));
    let reconciler = Reconciler::new(pool.clone(), Queue::new(pool), registry_of(provider));

    reconciler.run_once().await.expect("run").expect("job");
    assert_eq!(wait_reason(pool, op).await.len(), MAX_WAIT_REASON_CHARS);
}

/// The delete path records the provider's reason too.
#[tokio::test]
async fn a_provider_delete_wait_reason_is_recorded() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let id = insert_resource(pool, "fake", 1, 1, Some(now())).await;
    let (provider, _calls) = scripted(waiting(Some("waiting for the Proxmox task")));
    let reconciler = Reconciler::new(pool.clone(), Queue::new(pool), registry_of(provider));

    let outcome = reconciler.reconcile_resource(id).await.expect("reconcile");
    assert!(matches!(outcome, ReconcileOutcome::Waiting { .. }));
    let (op,): (Uuid,) = sqlx::query_as("select id from operations")
        .fetch_one(pool)
        .await
        .expect("operation");
    assert_eq!(wait_reason(pool, op).await, "waiting for the Proxmox task");
}

/// A provider that waits during an adoption step.
struct AdoptionWaits(Option<&'static str>);

#[async_trait::async_trait]
impl Provider for AdoptionWaits {
    fn kind(&self) -> &str {
        "vm"
    }
    async fn reconcile(&self, _: &mut EngineResource) -> Step {
        Step::Done
    }
    async fn delete(&self, _: &mut EngineResource) -> Step {
        Step::Done
    }
    async fn adoption_step(&self, _: Uuid, _: bool) -> crate::operations::AdoptionStep {
        ControlFlow::Continue(waiting(self.0))
    }
}

/// The adoption path records the provider's reason, or the constant.
#[tokio::test]
async fn an_adoption_wait_records_the_provider_reason() {
    for (reason, expected) in [
        (Some("copying the disk"), "copying the disk"),
        (None, PROVIDER_WAIT_REASON),
    ] {
        let Some((_test, db)) = test_db().await else {
            return;
        };
        let pool = db.pool();
        let (vm, _adoption) = adoption_fixture(pool).await;
        let op = api_operation(pool, vm, "adoption_prepare", 1).await;
        let engine = Reconciler::new(
            pool.clone(),
            Queue::new(pool),
            registry_of(AdoptionWaits(reason)),
        );
        engine.reconcile_resource(vm).await.expect("fence");
        api_request(pool, vm, op).await;
        let outcome = engine.run_once().await.expect("run").expect("job");
        assert!(matches!(outcome, ReconcileOutcome::Waiting { .. }));
        assert_eq!(wait_reason(pool, op).await, expected);
    }
}
