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

/// The history of one or more action names (the drift report reads
/// `drift.detected` and `drift.repaired`), newest first, bounded by `limit`.
///
/// Read-only and parameterized: the action list is bound as an array, never
/// interpolated into SQL. Callers pass the bound they need (the audit log
/// itself is unbounded).
pub async fn for_actions<'e>(
    db: impl PgExecutor<'e>,
    actions: &[String],
    limit: i64,
) -> Result<Vec<AuditEntry>> {
    Ok(sqlx::query_as(
        "SELECT id, at, actor_kind, actor_id, actor_name, project_id, action, target_kind, \
            target_id, operation_id, outcome, source_ip, detail \
         FROM audit_log WHERE action = any($1) ORDER BY at DESC, id DESC LIMIT $2",
    )
    .bind(actions)
    .bind(limit)
    .fetch_all(db)
    .await?)
}

#[cfg(test)]
#[path = "audit_tests.rs"]
mod tests;
