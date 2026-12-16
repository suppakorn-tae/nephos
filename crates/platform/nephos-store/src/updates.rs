//! Persistence for release metadata and update run progress.

use serde_json::Value;
use sqlx::{PgExecutor, PgPool};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::Result;

/// Release metadata; a missing verification time means it must not be offered.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Release {
    pub version: String,
    pub notes: String,
    pub published_at: OffsetDateTime,
    pub agent_sha256: String,
    pub agent_minisig: String,
    pub agent_path: String,
    pub verified_at: Option<OffsetDateTime>,
}

/// Stored progress for one administrator-initiated update.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct UpdateRun {
    pub id: Uuid,
    pub target_version: String,
    pub state: String,
    pub steps: Value,
    pub started_by: Uuid,
    pub started_at: OffsetDateTime,
    pub updated_at: OffsetDateTime,
    pub finished_at: Option<OffsetDateTime>,
}

/// Insert release metadata. Existing versions cannot be overwritten.
pub async fn insert_release<'e>(executor: impl PgExecutor<'e>, release: &Release) -> Result<()> {
    sqlx::query("INSERT INTO releases (version, notes, published_at, agent_sha256, agent_minisig, agent_path, verified_at) VALUES ($1, $2, $3, $4, $5, $6, $7)")
        .bind(&release.version).bind(&release.notes).bind(release.published_at)
        .bind(&release.agent_sha256).bind(&release.agent_minisig).bind(&release.agent_path)
        .bind(release.verified_at).execute(executor).await?;
    Ok(())
}

/// Read one release by version.
pub async fn get_release<'e>(
    executor: impl PgExecutor<'e>,
    version: &str,
) -> Result<Option<Release>> {
    Ok(
        sqlx::query_as::<_, Release>("SELECT * FROM releases WHERE version = $1")
            .bind(version)
            .fetch_optional(executor)
            .await?,
    )
}

/// Read the newest verified release by publication time, with a stable tie-break.
pub async fn latest_verified_release(pool: &PgPool) -> Result<Option<Release>> {
    Ok(sqlx::query_as::<_, Release>("SELECT * FROM releases WHERE verified_at IS NOT NULL ORDER BY published_at DESC, version DESC LIMIT 1")
        .fetch_optional(pool).await?)
}

/// Start a run only for a verified release and an existing user.
pub async fn create_run(
    pool: &PgPool,
    target_version: &str,
    started_by: Uuid,
    state: &str,
    steps: &Value,
) -> Result<UpdateRun> {
    Ok(sqlx::query_as::<_, UpdateRun>("INSERT INTO update_runs (target_version, started_by, state, steps) SELECT version, $2, $3, $4 FROM releases WHERE version = $1 AND verified_at IS NOT NULL RETURNING *")
        .bind(target_version).bind(started_by).bind(state).bind(steps).fetch_one(pool).await?)
}

/// Read a run by ID.
pub async fn get_run(pool: &PgPool, id: Uuid) -> Result<Option<UpdateRun>> {
    Ok(
        sqlx::query_as::<_, UpdateRun>("SELECT * FROM update_runs WHERE id = $1")
            .bind(id)
            .fetch_optional(pool)
            .await?,
    )
}

/// Replace a run's state and steps together; return the updated row. `None`
/// means no row changed: the run does not exist or is already finished (for
/// example stopped by an administrator), and a finished run is never changed.
pub async fn update_run<'e>(
    executor: impl PgExecutor<'e>,
    id: Uuid,
    state: &str,
    steps: &Value,
    finished_at: Option<OffsetDateTime>,
) -> Result<Option<UpdateRun>> {
    Ok(sqlx::query_as::<_, UpdateRun>("UPDATE update_runs SET state = $2, steps = $3, finished_at = $4, updated_at = now() WHERE id = $1 AND finished_at IS NULL RETURNING *")
        .bind(id).bind(state).bind(steps).bind(finished_at).fetch_optional(executor).await?)
}

#[cfg(test)]
#[path = "updates_tests.rs"]
mod tests;
