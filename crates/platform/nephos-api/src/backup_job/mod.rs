//! Admin view and edit of the pool backup job (STO-06, #756).
//!
//! The single Proxmox backup job that targets the Nephos pool (weekly, keep
//! two by default) is Nephos's desired state in `backup_jobs` (scope
//! `pool`). `GET /api/admin/backup-job` shows the stored job or the
//! defaults; `PUT /api/admin/backup-job` validates the schedule, applies the
//! job to Proxmox exactly once through `update_backup_job` (Proxmox replaces
//! the job with the same values, so running it twice gives the same result),
//! and then stores the desired state. Both routes require a global
//! administrator, checked before any database read or Proxmox call; an
//! invalid schedule or retention is refused before anything changes.
//! Proxmox's own error text is logged, never returned.

mod cron;
mod state;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router, middleware};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use utoipa::ToSchema;

use crate::AppState;
use crate::auth::{Caller, Error, ErrorView};

/// Path of `GET /api/admin/backup-job` and `PUT /api/admin/backup-job`.
pub const BACKUP_JOB_PATH: &str = "/api/admin/backup-job";

/// The default schedule: weekly, Monday at 01:00 (STO-06).
pub const DEFAULT_SCHEDULE: &str = "0 1 * * 1";
/// The default retention: two backups kept (STO-06).
pub const DEFAULT_RETENTION: i16 = 2;

/// The pool backup job calls the route needs (ARC-01): implemented by
/// `pve_client::PveClient`, whose guards only ever touch the job whose pool
/// is the Nephos pool; tests install a fake.
#[async_trait::async_trait]
pub trait BackupJobSource: Send + Sync {
    /// The single Proxmox backup job that targets the Nephos pool, if any.
    async fn backup_job(&self) -> pve_client::Result<Option<pve_client::BackupJob>>;
    /// Replace the Nephos pool backup job with `job`; refused when the job
    /// does not target the Nephos pool.
    async fn update_backup_job(&self, job: &pve_client::BackupJob) -> pve_client::Result<()>;
}

#[async_trait::async_trait]
impl BackupJobSource for pve_client::PveClient {
    async fn backup_job(&self) -> pve_client::Result<Option<pve_client::BackupJob>> {
        pve_client::PveClient::backup_job(self).await
    }
    async fn update_backup_job(&self, job: &pve_client::BackupJob) -> pve_client::Result<()> {
        pve_client::PveClient::update_backup_job(self, job).await
    }
}

/// The pool backup job as an administrator sees it: the stored desired
/// state, or the defaults (weekly, keep two) when no job is stored yet
/// (`is_default`).
#[derive(Debug, Serialize, ToSchema)]
pub struct BackupJobView {
    /// The cron schedule, e.g. `0 1 * * 1` (weekly).
    pub schedule: String,
    /// How many backups are kept (retention), at least one.
    pub retention: i16,
    /// The backup storage, or null when unset.
    pub storage: Option<String>,
    /// Whether the job runs.
    pub enabled: bool,
    /// The Proxmox job id, or null until the job has been applied.
    pub pve_job_id: Option<String>,
    /// True when this is the default job, not a stored one.
    pub is_default: bool,
}

impl BackupJobView {
    /// The defaults shown on a first view (STO-06: weekly, keep two).
    fn defaults() -> Self {
        Self {
            schedule: DEFAULT_SCHEDULE.to_owned(),
            retention: DEFAULT_RETENTION,
            storage: None,
            enabled: true,
            pve_job_id: None,
            is_default: true,
        }
    }
}

/// The stored pool job as one row of `backup_jobs`: schedule, keep-last,
/// target storage, enabled and the Proxmox job id.
type StoredJob = (String, i16, String, bool, Option<String>);

impl From<StoredJob> for BackupJobView {
    fn from((schedule, retention, storage, enabled, pve_job_id): StoredJob) -> Self {
        Self {
            schedule,
            retention,
            storage: Some(storage),
            enabled,
            pve_job_id,
            is_default: false,
        }
    }
}

/// The replacement for the pool backup job.
#[derive(Debug, Deserialize, ToSchema)]
pub struct BackupJobRequest {
    /// The cron schedule, e.g. `0 1 * * 1` (weekly).
    pub schedule: String,
    /// How many backups to keep, at least one.
    pub retention: i16,
    /// The backup storage the job writes to.
    pub storage: String,
    /// Whether the job runs.
    pub enabled: bool,
}

/// Why the backup job route refused; Proxmox's own text is logged, not
/// returned.
#[derive(Debug, thiserror::Error)]
pub enum BackupJobError {
    /// The caller check failed (no session, not an administrator, ...).
    #[error(transparent)]
    Auth(#[from] Error),
    /// A database read or write failed. The detail is logged, never returned.
    #[error(transparent)]
    Sql(#[from] sqlx::Error),
    /// The schedule is not a valid five-field cron expression.
    #[error("{0}")]
    InvalidSchedule(String),
    /// The retention is below one; a backup job must keep something.
    #[error("keep at least one backup")]
    Retention,
    /// Proxmox does not have the pool backup job yet: Nephos edits the job,
    /// it does not create it.
    #[error("the pool backup job does not exist in Proxmox yet")]
    NoJob,
    /// Proxmox could not be reached at all.
    #[error("Proxmox could not be reached; try again in a moment")]
    Unreachable,
    /// Proxmox answered unexpectedly while reading or updating the job.
    #[error(
        "the pool backup job could not be updated in Proxmox; try again \
             in a moment"
    )]
    Proxmox,
    /// No Proxmox connection is configured for this install.
    #[error("the pool backup job is not set up")]
    Unavailable,
}

impl IntoResponse for BackupJobError {
    fn into_response(self) -> Response {
        let (status, message) = match self {
            Self::Auth(error) => return error.into_response(),
            Self::Sql(error) => {
                // The only place the detail is used: the log.
                tracing::error!(detail = %error, "pool backup job database access failed");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "an internal error stopped the request; the server log has \
                     the detail"
                        .to_owned(),
                )
            }
            Self::InvalidSchedule(why) => (StatusCode::BAD_REQUEST, why),
            Self::Retention => (
                StatusCode::BAD_REQUEST,
                "keep at least one backup".to_owned(),
            ),
            Self::NoJob => (
                StatusCode::CONFLICT,
                "the pool backup job does not exist in Proxmox yet".to_owned(),
            ),
            Self::Unreachable => (
                StatusCode::SERVICE_UNAVAILABLE,
                "Proxmox could not be reached; try again in a moment".to_owned(),
            ),
            Self::Proxmox => (
                StatusCode::BAD_GATEWAY,
                "the pool backup job could not be updated in Proxmox; try again \
                 in a moment"
                    .to_owned(),
            ),
            Self::Unavailable => (
                StatusCode::SERVICE_UNAVAILABLE,
                "the pool backup job is not set up".to_owned(),
            ),
        };
        (status, Json(ErrorView { error: message })).into_response()
    }
}

/// Maps a Proxmox failure to a sanitized answer: unreachable `503`,
/// anything else `502`. The detail stays in the log.
fn backup_source_error(error: pve_client::Error) -> BackupJobError {
    tracing::warn!(error = %error, "the pool backup job call to Proxmox failed");
    if matches!(error, pve_client::Error::Transport(_)) {
        BackupJobError::Unreachable
    } else {
        BackupJobError::Proxmox
    }
}

/// The stored pool job, if any. The partial unique index keeps it to at
/// most one row.
async fn stored_job(pool: &PgPool) -> Result<Option<StoredJob>, sqlx::Error> {
    sqlx::query_as(
        "select schedule, keep_last, target_storage, enabled, pve_job_id \
         from backup_jobs where scope = 'pool' and vm_id is null",
    )
    .fetch_optional(pool)
    .await
}

/// Stores the desired pool job: updates the single pool-scope row, or
/// inserts it when none exists yet. The partial unique index on the pool
/// scope refuses a second row.
async fn store_job(
    pool: &PgPool,
    schedule: &str,
    retention: i16,
    storage: &str,
    enabled: bool,
    pve_job_id: &str,
) -> Result<(), sqlx::Error> {
    let updated = sqlx::query(
        "update backup_jobs set schedule = $1, keep_last = $2, \
         target_storage = $3, enabled = $4, pve_job_id = $5 \
         where scope = 'pool' and vm_id is null",
    )
    .bind(schedule)
    .bind(retention)
    .bind(storage)
    .bind(enabled)
    .bind(pve_job_id)
    .execute(pool)
    .await?;
    if updated.rows_affected() > 0 {
        return Ok(());
    }
    sqlx::query(
        "insert into backup_jobs (scope, vm_id, schedule, keep_last, \
         target_storage, enabled, pve_job_id) \
         values ('pool', null, $1, $2, $3, $4, $5)",
    )
    .bind(schedule)
    .bind(retention)
    .bind(storage)
    .bind(enabled)
    .bind(pve_job_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// The backup job sub-router, with caller resolution ahead of the handler.
pub fn router(state: AppState) -> Router<AppState> {
    Router::new()
        .route(BACKUP_JOB_PATH, get(get_backup_job).put(put_backup_job))
        .layer(middleware::from_fn_with_state(
            state,
            crate::auth::resolve_caller,
        ))
}

/// `GET /api/admin/backup-job` — the pool backup job, or the defaults
/// (weekly, keep two) when no job is stored yet. Administrator-only; the
/// check runs before anything else.
#[utoipa::path(
    get,
    path = "/api/admin/backup-job",
    tag = "admin",
    responses(
        (status = 200, description = "The pool backup job, or its defaults", body = BackupJobView),
        (status = 401, description = "Not signed in", body = ErrorView),
        (status = 403, description = "Only administrators may view the backup job", body = ErrorView),
    )
)]
pub async fn get_backup_job(
    State(state): State<AppState>,
    caller: Caller,
) -> Result<Json<BackupJobView>, BackupJobError> {
    caller.require_admin()?;
    let stored = stored_job(state.db().pool()).await?;
    Ok(Json(
        stored
            .map(BackupJobView::from)
            .unwrap_or_else(BackupJobView::defaults),
    ))
}

/// `PUT /api/admin/backup-job` — validate the edit, apply it to Proxmox
/// exactly once (`update_backup_job` replaces the job, so a second apply
/// gives the same result), then store the desired state. Administrator-only;
/// an invalid schedule or retention is refused before any database write or
/// Proxmox call.
#[utoipa::path(
    put,
    path = "/api/admin/backup-job",
    tag = "admin",
    request_body = BackupJobRequest,
    responses(
        (status = 200, description = "The updated pool backup job", body = BackupJobView),
        (status = 400, description = "The schedule is not a valid cron expression, or the retention is below one", body = ErrorView),
        (status = 401, description = "Not signed in", body = ErrorView),
        (status = 403, description = "Only administrators may edit the backup job", body = ErrorView),
        (status = 409, description = "Proxmox does not have the pool backup job yet", body = ErrorView),
        (status = 502, description = "Proxmox answered unexpectedly", body = ErrorView),
        (status = 503, description = "Proxmox could not be reached, or the job is not set up", body = ErrorView),
    )
)]
pub async fn put_backup_job(
    State(state): State<AppState>,
    caller: Caller,
    Json(request): Json<BackupJobRequest>,
) -> Result<Json<BackupJobView>, BackupJobError> {
    caller.require_admin()?;
    // Both checks run before any write or Proxmox call: an invalid edit
    // changes nothing anywhere.
    cron::validate(&request.schedule).map_err(BackupJobError::InvalidSchedule)?;
    if request.retention < 1 {
        return Err(BackupJobError::Retention);
    }
    let source = state.backup_job_source().await?;
    // Read the live job first: Nephos edits the existing pool job (the id
    // comes from Proxmox), it never creates one.
    let live = source.backup_job().await.map_err(backup_source_error)?;
    let Some(live) = live else {
        return Err(BackupJobError::NoJob);
    };
    // The replacement job: the same id and pool, the edited values.
    // `update_backup_job` refuses a job whose pool is not the Nephos pool.
    let updated = pve_client::BackupJob {
        id: live.id.clone(),
        pool: live.pool.clone(),
        storage: Some(request.storage.clone()),
        schedule: Some(request.schedule.clone()),
        retention: Some(request.retention.to_string()),
        enabled: request.enabled,
        comment: live.comment.clone(),
    };
    source
        .update_backup_job(&updated)
        .await
        .map_err(backup_source_error)?;
    // The desired state is stored only after Proxmox accepted it; a retry
    // re-applies the same values, which is the same result.
    store_job(
        state.db().pool(),
        &request.schedule,
        request.retention,
        &request.storage,
        request.enabled,
        &updated.id,
    )
    .await?;
    Ok(Json(BackupJobView {
        schedule: request.schedule,
        retention: request.retention,
        storage: Some(request.storage),
        enabled: request.enabled,
        pve_job_id: Some(updated.id),
        is_default: false,
    }))
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
