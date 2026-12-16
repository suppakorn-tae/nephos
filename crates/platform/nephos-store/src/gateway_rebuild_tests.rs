//! Tests for the gateway rebuild request.

use super::*;
use crate::{Database, TestDatabase};

async fn gateway(pool: &sqlx::PgPool, deleting: bool) -> Uuid {
    sqlx::query_scalar(
        "WITH project AS (INSERT INTO projects (name) VALUES ('proj') RETURNING id)
         INSERT INTO resources (project_id, kind, name, phase, deleting_at)
         SELECT id, 'gateway', 'gateway-1', 'ready', CASE WHEN $1 THEN now() END FROM project
         RETURNING id",
    )
    .bind(deleting)
    .fetch_one(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn each_request_counts_once_and_records_one_operation() {
    let Ok(test) = TestDatabase::new().await else {
        eprintln!("no test Postgres");
        return;
    };
    let db = Database::connect(test.url()).await.unwrap();
    let pool = db.pool();
    let id = gateway(pool, false).await;
    let mut tx = pool.begin().await.unwrap();
    let (first, op) = request_rebuild(&mut tx, id, None).await.unwrap().unwrap();
    assert_eq!(first, 1);
    let (second, _) = request_rebuild(&mut tx, id, None).await.unwrap().unwrap();
    assert_eq!(second, 2);
    tx.commit().await.unwrap();
    let (spec, generation, phase): (serde_json::Value, i64, String) =
        sqlx::query_as("SELECT spec, generation, phase::text FROM resources WHERE id = $1")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(spec["rebuild"], 2);
    assert_eq!((generation, phase.as_str()), (3, "updating"));
    let (action, target): (String, i64) =
        sqlx::query_as("SELECT action, target_generation FROM operations WHERE id = $1")
            .bind(op)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!((action.as_str(), target), ("update", 2));
}

#[tokio::test]
async fn a_missing_or_deleting_gateway_is_not_rebuilt() {
    let Ok(test) = TestDatabase::new().await else {
        eprintln!("no test Postgres");
        return;
    };
    let db = Database::connect(test.url()).await.unwrap();
    let pool = db.pool();
    let mut conn = pool.acquire().await.unwrap();
    assert!(
        request_rebuild(&mut conn, Uuid::now_v7(), None)
            .await
            .unwrap()
            .is_none()
    );
    let deleting = gateway(pool, true).await;
    assert!(
        request_rebuild(&mut conn, deleting, None)
            .await
            .unwrap()
            .is_none()
    );
}
