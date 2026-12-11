//! Alerts with per-user read state (MON-05): create an alert (deduplicated
//! by resource and type while open), resolve it, list the alerts of a
//! user's projects with read state, and mark alerts read.
//!
//! The `alerts` table and the per-user `alert_reads` table already exist
//! (migration `0001_init.sql`); the partial unique index on
//! `alerts (resource_id, alert_type) where resolved_at is null` enforces
//! one open alert per resource and type at the database level.

use sqlx::PgPool;
use time::OffsetDateTime;
use uuid::Uuid;

use thiserror::Error;

/// Why an alert operation did not happen.
#[derive(Debug, Error)]
pub enum Error {
    /// The database refused the query.
    #[error("database: {0}")]
    Sql(#[from] sqlx::Error),
    /// The same resource and alert type already has an open alert.
    #[error("an open alert already exists for this resource and alert type")]
    Exists,
}

/// `Result` with the alert error attached.
pub type Result<T> = std::result::Result<T, Error>;

/// One alert, with the calling user's read state: `read_at` is `None` when
/// the user has not read it yet.
#[derive(Clone, Debug, PartialEq, Eq, sqlx::FromRow)]
pub struct Alert {
    pub id: Uuid,
    pub project_id: Uuid,
    pub resource_id: Option<Uuid>,
    pub alert_type: String,
    pub message: String,
    pub raised_at: OffsetDateTime,
    pub resolved_at: Option<OffsetDateTime>,
    pub read_at: Option<OffsetDateTime>,
}

/// Creates an alert for `resource_id` in `project_id`. While an open alert
/// (`resolved_at is null`) for the same resource and type exists, no new
/// row is written and the existing alert is returned instead; once the
/// alert is resolved, creating the same pair makes a new alert.
pub async fn create(
    pool: &PgPool,
    project_id: Uuid,
    resource_id: Uuid,
    alert_type: &str,
    message: &str,
) -> Result<Alert> {
    let mut retried = false;
    loop {
        // The partial unique index turns a duplicate open alert into a
        // no-op: `ON CONFLICT ... DO NOTHING RETURNING` yields no row.
        if let Some(alert) = insert_open(pool, project_id, resource_id, alert_type, message).await?
        {
            return Ok(alert);
        }
        // A concurrent transaction owns the open alert: return it instead of
        // duplicating it.
        if let Some(existing) = open_alert(pool, resource_id, alert_type).await? {
            return Ok(existing);
        }
        // The conflicting alert was resolved between the two queries: retry
        // the insert once so a fresh alert is created for the pair.
        if retried {
            return Err(Error::Exists);
        }
        retried = true;
    }
}

async fn insert_open(
    pool: &PgPool,
    project_id: Uuid,
    resource_id: Uuid,
    alert_type: &str,
    message: &str,
) -> Result<Option<Alert>> {
    let alert = sqlx::query_as::<_, Alert>(
        "insert into alerts (project_id, resource_id, alert_type, message) \
         values ($1, $2, $3, $4) \
         on conflict (resource_id, alert_type) where (resolved_at is null) do nothing \
         returning id, project_id, resource_id, alert_type, message, \
          raised_at, resolved_at, null::timestamptz as read_at",
    )
    .bind(project_id)
    .bind(resource_id)
    .bind(alert_type)
    .bind(message)
    .fetch_optional(pool)
    .await?;
    Ok(alert)
}

async fn open_alert(pool: &PgPool, resource_id: Uuid, alert_type: &str) -> Result<Option<Alert>> {
    let alert = sqlx::query_as::<_, Alert>(
        "select id, project_id, resource_id, alert_type, message, raised_at, resolved_at, \
         null::timestamptz as read_at \
         from alerts \
         where resource_id = $1 and alert_type = $2 and resolved_at is null",
    )
    .bind(resource_id)
    .bind(alert_type)
    .fetch_optional(pool)
    .await?;
    Ok(alert)
}

/// Resolves `id` by setting `resolved_at = now()`, but only while it is open.
///
/// Returns `true` when an open alert was resolved, `false` when it was
/// already resolved or does not exist. Safe to run twice: the second call
/// returns `false` and changes nothing.
pub async fn resolve(pool: &PgPool, id: Uuid) -> Result<bool> {
    let updated =
        sqlx::query("update alerts set resolved_at = now() where id = $1 and resolved_at is null")
            .bind(id)
            .execute(pool)
            .await?;
    Ok(updated.rows_affected() == 1)
}

/// Every alert of a project `user_id` is a member of, newest first, with
/// the user's read state: `read_at is null` means unread. Projects are
/// scoped through `project_effective_members`, the established read path
/// for a user's projects.
pub async fn list_for_user(pool: &PgPool, user_id: Uuid) -> Result<Vec<Alert>> {
    let alerts = sqlx::query_as::<_, Alert>(
        "select a.id, a.project_id, a.resource_id, a.alert_type, a.message, \
         a.raised_at, a.resolved_at, r.read_at \
         from alerts a \
         join projects p on p.id = a.project_id and p.deleting_at is null \
         left join alert_reads r on r.alert_id = a.id and r.user_id = $1 \
         where exists ( \
             select 1 from project_effective_members e \
             where e.project_id = a.project_id and e.user_id = $1 \
         ) \
         order by a.raised_at desc",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await?;
    Ok(alerts)
}

/// Records that `user_id` read `alert_id`. Idempotent: repeating this is a
/// no-op, and one user's read mark never changes another user's list.
pub async fn mark_read(pool: &PgPool, alert_id: Uuid, user_id: Uuid) -> Result<()> {
    sqlx::query(
        "insert into alert_reads (alert_id, user_id) values ($1, $2) \
         on conflict (alert_id, user_id) do nothing",
    )
    .bind(alert_id)
    .bind(user_id)
    .execute(pool)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests;
