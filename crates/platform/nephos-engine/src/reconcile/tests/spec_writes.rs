//! Reconciler tests: the engine never writes `resources.spec`.

use super::*;

/// Changes the spec through the API's path while the job is leased.
struct SpecChangedDuringRun(sqlx::PgPool);

#[async_trait::async_trait]
impl Provider for SpecChangedDuringRun {
    fn kind(&self) -> &str {
        "fake"
    }

    async fn reconcile(&self, resource: &mut EngineResource) -> Step {
        sqlx::query("update resources set spec = $2, generation = generation + 1 where id = $1")
            .bind(resource.id)
            .bind(serde_json::json!({ "from": "api" }))
            .execute(&self.0)
            .await
            .expect("api spec write");
        // The engine's copy is stale and is even edited locally.
        resource.spec = serde_json::json!({ "from": "engine" });
        resource.mark_observed();
        resource.phase = Phase::Ready;
        Step::Done
    }

    async fn delete(&self, _resource: &mut EngineResource) -> Step {
        Step::Done
    }
}

#[tokio::test]
async fn a_spec_written_during_a_run_survives_the_step_commit() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let id = insert_resource_with_spec(
        pool,
        "fake",
        1,
        0,
        None,
        Some(serde_json::json!({ "from": "start" })),
    )
    .await;
    let op = api_operation(pool, id, "create", 1).await;
    api_request(pool, id, op).await;

    let reconciler = Reconciler::new(
        pool.clone(),
        Queue::new(pool),
        registry_of(SpecChangedDuringRun(pool.clone())),
    );
    reconciler.run_once().await.expect("run").expect("a job");

    let r = read_resource(pool, id).await;
    assert_eq!(r.spec, serde_json::json!({ "from": "api" }));
    assert_eq!(r.generation, 2);
}
