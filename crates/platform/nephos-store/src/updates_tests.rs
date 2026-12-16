//! Database tests for releases and update runs.

use super::*;
use crate::{Database, TestDatabase};
use serde_json::json;

fn release(version: &str, published_at: OffsetDateTime, verified: bool) -> Release {
    Release {
        version: version.into(),
        notes: "notes".into(),
        published_at,
        agent_sha256: "checksum".into(),
        agent_minisig: "signature".into(),
        agent_path: "/data/agent".into(),
        verified_at: verified.then_some(published_at),
    }
}

#[tokio::test]
async fn releases_and_run_progress() {
    let test = TestDatabase::new().await.expect("test postgres");
    let db = Database::connect(test.url()).await.expect("migrate");
    let pool = db.pool();
    let now = OffsetDateTime::now_utc().replace_nanosecond(0).unwrap();
    assert!(latest_verified_release(pool).await.unwrap().is_none());
    insert_release(pool, &release("1", now, true))
        .await
        .unwrap();
    insert_release(pool, &release("2", now + time::Duration::seconds(1), false))
        .await
        .unwrap();
    let latest = latest_verified_release(pool).await.unwrap().unwrap();
    assert_eq!(latest.version, "1");
    assert_eq!(latest.agent_minisig, "signature");
    assert!(
        insert_release(pool, &release("1", now, true))
            .await
            .is_err()
    );
    let user: Uuid = sqlx::query_scalar("INSERT INTO users (username, first_name, last_name) VALUES ('admin', 'A', 'B') RETURNING id")
        .fetch_one(pool).await.unwrap();
    assert!(
        create_run(pool, "2", user, "pending", &json!([]))
            .await
            .is_err()
    );
    assert!(
        create_run(pool, "missing", user, "pending", &json!([]))
            .await
            .is_err()
    );
    let run = create_run(pool, "1", user, "pending", &json!([{"state":"pending"}]))
        .await
        .unwrap();
    assert_eq!(run.target_version, "1");
    assert_eq!(run.started_by, user);
    let steps = json!([{"state":"running"}]);
    let changed = update_run(pool, run.id, "running", &steps, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(changed.state, "running");
    assert_eq!(changed.steps, steps);
    let finished = update_run(
        pool,
        run.id,
        "failed",
        &json!([{"state":"failed", "reason":"failure"}]),
        Some(now),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(finished.finished_at, Some(now));
    // A finished run is never changed: no row changes and it stays finished.
    assert!(
        update_run(pool, run.id, "running", &steps, None)
            .await
            .unwrap()
            .is_none()
    );
    let kept = get_run(pool, run.id).await.unwrap().unwrap();
    assert_eq!(
        (kept.state.as_str(), kept.finished_at),
        ("failed", Some(now))
    );
    assert_eq!(
        get_run(pool, run.id).await.unwrap().unwrap().state,
        "failed"
    );
    assert!(
        update_run(pool, Uuid::now_v7(), "running", &steps, None)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn migration_upgrades_previous_head_preserving_data() {
    use std::borrow::Cow;
    let test = TestDatabase::new().await.expect("test postgres");
    let pool = PgPool::connect(test.url()).await.unwrap();
    let old = sqlx::migrate::Migrator {
        migrations: Cow::Owned(
            crate::MIGRATOR
                .iter()
                .filter(|m| m.version < 24)
                .cloned()
                .collect(),
        ),
        ..sqlx::migrate::Migrator::DEFAULT
    };
    old.run(&pool).await.unwrap();
    sqlx::query("INSERT INTO users (username, first_name, last_name) VALUES ('admin', 'A', 'B')")
        .execute(&pool)
        .await
        .unwrap();
    crate::MIGRATOR.run(&pool).await.unwrap();
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM users WHERE username = 'admin'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 1);
    assert!(latest_verified_release(&pool).await.unwrap().is_none());
}
