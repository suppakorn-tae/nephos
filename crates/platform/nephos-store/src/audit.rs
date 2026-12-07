//! The audit log (NFR-04): one append-only row per operation and per admin
//! change, written in the same transaction as the change itself (architecture
//! §Security). The table has no foreign keys on its targets, so the history
//! outlives what it describes (DB-08).

use std::net::IpAddr;

use serde_json::Value;
use sqlx::PgExecutor;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::Result;

/// Who did it. Mirrors the `actor_kind` enum.
#[derive(Clone, Copy, PartialEq, Eq, Debug, sqlx::Type)]
#[sqlx(type_name = "actor_kind", rename_all = "lowercase")]
pub enum ActorKind {
    /// A signed-in person.
    User,
    /// Nephos itself (the engine, a retention job, a reconciler).
    System,
    /// A `nephos-node` host agent.
    Agent,
}

/// How it ended. Stored as text; the table checks the three values.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Outcome {
    /// It happened.
    Ok,
    /// It was attempted and failed.
    Failed,
    /// It was refused (authorisation, quota, isolation guard).
    Denied,
}

impl Outcome {
    /// The value stored in `audit_log.outcome`.
    pub fn as_str(self) -> &'static str {
        match self {
            Outcome::Ok => "ok",
            Outcome::Failed => "failed",
            Outcome::Denied => "denied",
        }
    }
}

/// One audit row to write: who, what, when (the database sets `at`), outcome.
#[derive(Clone, Debug)]
pub struct NewAuditEntry {
    /// Kind of the actor.
    pub actor_kind: ActorKind,
    /// The user's ID, when the actor is a user. Set to null if the user is deleted.
    pub actor_id: Option<Uuid>,
    /// The actor's name as it was now: a copy for history.
    pub actor_name: String,
    /// The project the action belongs to, if any (no FK: history).
    pub project_id: Option<Uuid>,
    /// What was done, lower-case with underscores or dots (`vm.create`).
    pub action: String,
    /// Kind of the thing acted on (`virtual_machine`).
    pub target_kind: Option<String>,
    /// ID of the thing acted on.
    pub target_id: Option<Uuid>,
    /// The operation this belongs to, if any.
    pub operation_id: Option<Uuid>,
    /// How it ended.
    pub outcome: Outcome,
    /// Where the request came from.
    pub source_ip: Option<IpAddr>,
    /// Anything else worth keeping, as JSON.
    pub detail: Option<Value>,
}

/// A stored audit row.
#[derive(Clone, Debug, sqlx::FromRow)]
pub struct AuditEntry {
    /// Row ID (grows with insertion order).
    pub id: i64,
    /// When it was written (UTC).
    pub at: OffsetDateTime,
    /// Kind of the actor.
    pub actor_kind: ActorKind,
    /// The user's ID, when known.
    pub actor_id: Option<Uuid>,
    /// The actor's name at the time.
    pub actor_name: String,
    /// The project it belongs to.
    pub project_id: Option<Uuid>,
    /// What was done.
    pub action: String,
    /// Kind of the target.
    pub target_kind: Option<String>,
    /// ID of the target.
    pub target_id: Option<Uuid>,
    /// The operation it belongs to.
    pub operation_id: Option<Uuid>,
    /// `ok`, `failed` or `denied`.
    pub outcome: String,
    /// Where the request came from.
    pub source_ip: Option<IpAddr>,
    /// Extra JSON detail.
    pub detail: Option<Value>,
}

/// Appends one row and returns its ID.
///
/// Pass `&mut *tx` to write it in the same transaction as the change it
/// records; the row then exists if and only if the change committed.
pub async fn record<'e>(db: impl PgExecutor<'e>, entry: &NewAuditEntry) -> Result<i64> {
    let (id,): (i64,) = sqlx::query_as(
        "INSERT INTO audit_log (actor_kind, actor_id, actor_name, project_id, action, \
            target_kind, target_id, operation_id, outcome, source_ip, detail) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11) RETURNING id",
    )
    .bind(entry.actor_kind)
    .bind(entry.actor_id)
    .bind(&entry.actor_name)
    .bind(entry.project_id)
    .bind(&entry.action)
    .bind(&entry.target_kind)
    .bind(entry.target_id)
    .bind(entry.operation_id)
    .bind(entry.outcome.as_str())
    .bind(entry.source_ip)
    .bind(&entry.detail)
    .fetch_one(db)
    .await?;
    Ok(id)
}

/// The history of one target (a resource, a user), newest first. Uses the
/// `(target_id, at desc)` index.
pub async fn for_target<'e>(
    db: impl PgExecutor<'e>,
    target_id: Uuid,
    limit: i64,
) -> Result<Vec<AuditEntry>> {
    Ok(sqlx::query_as(
        "SELECT id, at, actor_kind, actor_id, actor_name, project_id, action, target_kind, \
            target_id, operation_id, outcome, source_ip, detail \
         FROM audit_log WHERE target_id = $1 ORDER BY at DESC, id DESC LIMIT $2",
    )
    .bind(target_id)
    .bind(limit)
    .fetch_all(db)
    .await?)
}

#[cfg(test)]
mod tests {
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
        sqlx::query(
            "INSERT INTO settings (key, value) VALUES ('audit.retention_months', '12'::jsonb)",
        )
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
}
