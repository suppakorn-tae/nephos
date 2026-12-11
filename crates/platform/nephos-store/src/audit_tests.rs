//! Tests for the audit log (audit.rs): append, read-back and the
//! append-only / retention guards.

use super::*;
use crate::{Database, TestDatabase};

fn entry(action: &str, target: Uuid) -> NewAuditEntry {
    NewAuditEntry {
        actor_kind: ActorKind::User,
        actor_id: None,
        actor_name: "alice".into(),
        project_id: Some(Uuid::now_v7()),
        action: action.into(),
        target_kind: Some("virtual_machine".into()),
        target_id: Some(target),
        operation_id: None,
        outcome: Outcome::Ok,
        source_ip: Some("10.10.40.7".parse().expect("ip")),
        detail: Some(serde_json::json!({"size": "small"})),
    }
}

#[tokio::test]
async fn records_and_reads_back_a_target_history() {
    let Ok(test) = TestDatabase::new().await else {
        eprintln!("no test Postgres");
        return;
    };
    let db = Database::connect(test.url()).await.expect("connect");
    let target = Uuid::now_v7();
    record(db.pool(), &entry("vm.create", target))
        .await
        .expect("record");
    let mut failed = entry("vm.start", target);
    failed.outcome = Outcome::Failed;
    record(db.pool(), &failed).await.expect("record");
    record(db.pool(), &entry("vm.create", Uuid::now_v7()))
        .await
        .expect("other target");

    let rows = for_target(db.pool(), target, 10).await.expect("list");
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].action, "vm.start", "newest first");
    assert_eq!(rows[0].outcome, "failed");
    assert_eq!(rows[1].actor_name, "alice");
    assert_eq!(rows[1].actor_kind, ActorKind::User);
    assert_eq!(rows[1].source_ip, Some("10.10.40.7".parse().expect("ip")));
}

#[tokio::test]
async fn rolled_back_change_leaves_no_audit_row() {
    let Ok(test) = TestDatabase::new().await else {
        eprintln!("no test Postgres");
        return;
    };
    let db = Database::connect(test.url()).await.expect("connect");
    let target = Uuid::now_v7();
    let mut tx = db.pool().begin().await.expect("begin");
    record(&mut *tx, &entry("vm.delete", target))
        .await
        .expect("record");
    tx.rollback().await.expect("rollback");
    let rows = for_target(db.pool(), target, 10).await.expect("list");
    assert!(rows.is_empty(), "audit is written with the change");
}

#[tokio::test]
async fn update_and_delete_are_refused_insert_is_not() {
    let Ok(test) = TestDatabase::new().await else {
        eprintln!("no test Postgres");
        return;
    };
    let db = Database::connect(test.url()).await.expect("connect");

    // The trigger does not affect INSERT.
    let id = record(db.pool(), &entry("vm.create", Uuid::now_v7()))
        .await
        .expect("insert works");

    // UPDATE is refused.
    let err = sqlx::query("UPDATE audit_log SET action = 'tampered' WHERE id = $1")
        .bind(id)
        .execute(db.pool())
        .await
        .expect_err("UPDATE must fail");
    assert!(
        err.to_string().contains("append-only"),
        "the refusal names the rule: {err}"
    );

    // DELETE is refused while retention is off (the default).
    let err = sqlx::query("DELETE FROM audit_log WHERE id = $1")
        .bind(id)
        .execute(db.pool())
        .await
        .expect_err("DELETE must fail");
    assert!(
        err.to_string().contains("append-only"),
        "the refusal names the rule: {err}"
    );

    // The row survived both attempts.
    let (count,): (i64,) = sqlx::query_as("SELECT count(*) FROM audit_log WHERE id = $1")
        .bind(id)
        .fetch_one(db.pool())
        .await
        .expect("count");
    assert_eq!(count, 1, "the row is still there");
}

#[tokio::test]
async fn retention_deletes_only_rows_older_than_the_setting() {
    let Ok(test) = TestDatabase::new().await else {
        eprintln!("no test Postgres");
        return;
    };
    let db = Database::connect(test.url()).await.expect("connect");

    // The sanctioned path (design.md): retention on for 12 months.
    sqlx::query("INSERT INTO settings (key, value) VALUES ('audit.retention_months', '12'::jsonb)")
        .execute(db.pool())
        .await
        .expect("turn retention on");

    // A recent row is still protected.
    let recent = record(db.pool(), &entry("vm.create", Uuid::now_v7()))
        .await
        .expect("insert recent");
    let err = sqlx::query("DELETE FROM audit_log WHERE id = $1")
        .bind(recent)
        .execute(db.pool())
        .await
        .expect_err("a recent row must not be deleted");
    assert!(
        err.to_string().contains("not older than"),
        "the refusal says why: {err}"
    );

    // A row past the retention window goes.
    let (old,): (i64,) = sqlx::query_as(
        "INSERT INTO audit_log (at, actor_kind, actor_name, action, outcome) \
         VALUES (now() - interval '13 months', 'system', 'retention', 'audit.retention', 'ok') \
         RETURNING id",
    )
    .fetch_one(db.pool())
    .await
    .expect("insert old row");
    sqlx::query("DELETE FROM audit_log WHERE id = $1")
        .bind(old)
        .execute(db.pool())
        .await
        .expect("retention may delete old rows");
    let (count,): (i64,) = sqlx::query_as("SELECT count(*) FROM audit_log WHERE id = $1")
        .bind(old)
        .fetch_one(db.pool())
        .await
        .expect("count");
    assert_eq!(count, 0, "the old row is gone");
}

#[tokio::test]
async fn deleting_an_actor_user_nulls_actor_id_and_keeps_the_row() {
    let Ok(test) = TestDatabase::new().await else {
        eprintln!("no test Postgres");
        return;
    };
    let db = Database::connect(test.url()).await.expect("connect");

    // A user whose audit rows reference her through the FK, like a real
    // actor (AUTH-07: the UUID never changes; the row outlives the user).
    let (user_id,): (Uuid,) = sqlx::query_as(
        "INSERT INTO users (username, first_name, last_name, email) \
         VALUES ('alice', 'Alice', 'Smith', 'alice@example.com') RETURNING id",
    )
    .fetch_one(db.pool())
    .await
    .expect("insert user");
    let target = Uuid::now_v7();
    let (audit_id,): (i64,) = sqlx::query_as(
        "INSERT INTO audit_log \
         (actor_kind, actor_id, actor_name, project_id, action, target_kind, target_id, \
          outcome, source_ip, detail) \
         VALUES ('user', $1, 'alice', $2, 'vm.delete', 'virtual_machine', $3, 'ok', \
                 '10.10.40.7', '{}'::jsonb) RETURNING id",
    )
    .bind(user_id)
    .bind(Uuid::now_v7())
    .bind(target)
    .fetch_one(db.pool())
    .await
    .expect("insert audit row with actor");

    // Deleting the user must succeed: the FK's ON DELETE SET NULL update is
    // the one sanctioned UPDATE (NFR-04 keeps the row, not the actor).
    sqlx::query("DELETE FROM users WHERE id = $1")
        .bind(user_id)
        .execute(db.pool())
        .await
        .expect("the trigger must let the FK null actor_id");

    let (actor_id,): (Option<Uuid>,) =
        sqlx::query_as("SELECT actor_id FROM audit_log WHERE id = $1")
            .bind(audit_id)
            .fetch_one(db.pool())
            .await
            .expect("row survives the user deletion");
    assert_eq!(actor_id, None, "actor_id was set to null by the FK");
}

#[tokio::test]
async fn null_retention_setting_refuses_every_delete() {
    let Ok(test) = TestDatabase::new().await else {
        eprintln!("no test Postgres");
        return;
    };
    let db = Database::connect(test.url()).await.expect("connect");

    // The setting row exists, but its value is JSON null: the "setting
    // absent" check passes, and the cast yields SQL NULL without raising.
    // The trigger must fail closed, not silently allow the delete.
    sqlx::query(
        "INSERT INTO settings (key, value) \
         VALUES ('audit.retention_months', 'null'::jsonb)",
    )
    .execute(db.pool())
    .await
    .expect("insert JSON-null retention");

    let id = record(db.pool(), &entry("vm.create", Uuid::now_v7()))
        .await
        .expect("insert works");

    let err = sqlx::query("DELETE FROM audit_log WHERE id = $1")
        .bind(id)
        .execute(db.pool())
        .await
        .expect_err("DELETE must fail");
    let code = err
        .as_database_error()
        .and_then(|d| d.code().map(|c| c.to_string()));
    assert!(
        matches!(code.as_deref(), Some("42501")),
        "refused with the insufficient-privilege errcode: {err}"
    );
    assert!(
        err.to_string().contains("retention is off"),
        "the refusal names the rule: {err}"
    );

    // The row survived.
    let (count,): (i64,) = sqlx::query_as("SELECT count(*) FROM audit_log WHERE id = $1")
        .bind(id)
        .fetch_one(db.pool())
        .await
        .expect("count");
    assert_eq!(count, 1, "the row is still there");
}

#[tokio::test]
async fn truncate_is_refused() {
    let Ok(test) = TestDatabase::new().await else {
        eprintln!("no test Postgres");
        return;
    };
    let db = Database::connect(test.url()).await.expect("connect");

    let id = record(db.pool(), &entry("vm.create", Uuid::now_v7()))
        .await
        .expect("insert works");

    // Row triggers do not fire on TRUNCATE; the statement-level guard does.
    let err = sqlx::query("TRUNCATE audit_log")
        .execute(db.pool())
        .await
        .expect_err("TRUNCATE must fail");
    let code = err
        .as_database_error()
        .and_then(|d| d.code().map(|c| c.to_string()));
    assert!(
        matches!(code.as_deref(), Some("42501")),
        "refused with the insufficient-privilege errcode: {err}"
    );
    assert!(
        err.to_string().contains("TRUNCATE is refused"),
        "the refusal names the rule: {err}"
    );

    // The row survived.
    let (count,): (i64,) = sqlx::query_as("SELECT count(*) FROM audit_log WHERE id = $1")
        .bind(id)
        .fetch_one(db.pool())
        .await
        .expect("count");
    assert_eq!(count, 1, "the row is still there");
}
