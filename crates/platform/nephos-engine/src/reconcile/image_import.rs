//! Dispatch project image builds through the engine's existing job lease.

use nephos_prov_image::import::{ImportWorker, Outcome, build_id, error_chain, mark_failed};

use super::finalize::error_text;
use super::*;

/// Consecutive failed attempts before an import settles as failed.
pub(super) const IMPORT_MAX_ATTEMPTS: i32 = 10;
/// How often an import that is still in progress (not failing) is polled.
const IMPORT_POLL: StdDuration = StdDuration::from_secs(60);
/// The wait after the first failed attempt; it doubles per attempt.
const IMPORT_BACKOFF_BASE: StdDuration = StdDuration::from_secs(60);
/// The longest wait between two attempts.
const IMPORT_BACKOFF_MAX: StdDuration = StdDuration::from_secs(30 * 60);

impl Reconciler {
    /// Installs the worker for explicitly enabled URL imports.
    #[must_use]
    pub fn with_image_import(mut self, worker: Option<ImportWorker>) -> Self {
        self.image_import = worker;
        self
    }

    pub(super) async fn run_image_import(
        &self,
        job: &Job,
        worker: &WorkerId,
    ) -> Result<ReconcileOutcome> {
        let Some(build) = build_id(&job.dedupe_key) else {
            self.queue.complete(job.id, worker).await?;
            return Ok(ReconcileOutcome::Current);
        };
        if self.read_only() {
            let run_after = self.put_back(job.id, worker, RECHECK_AFTER).await?;
            return Ok(ReconcileOutcome::Waiting { run_after });
        }
        let result = self
            .with_heartbeat(job, worker, async {
                if let Some(import) = &self.image_import {
                    Ok((import.run_or_wait(&self.pool, build).await?, IMPORT_POLL))
                } else if mark_failed(&mut *self.pool.acquire().await?, build).await? {
                    Ok((Outcome::Done, IMPORT_POLL))
                } else {
                    // Nothing here can finish the cleanup of a test clone or
                    // transfer: say so, and look again only at the capped backoff.
                    tracing::warn!(
                        build_id = %build, job_id = %job.id,
                        "project image import cannot settle: no import worker and cleanup is pending"
                    );
                    Ok((
                        Outcome::Waiting("cleanup of a test clone or transfer (no import worker)"),
                        IMPORT_BACKOFF_MAX,
                    ))
                }
            })
            .await;
        match result {
            Ok((Outcome::Done, _)) => {
                self.queue.complete(job.id, worker).await?;
                Ok(ReconcileOutcome::Current)
            }
            // Still in progress is not a failure: no attempt is counted and
            // nothing is logged as one; the job polls again after `poll`.
            // A wait older than six hours is flagged in `last_error` and the log.
            Ok((Outcome::Waiting(reason), poll)) => {
                log_wait(job, build);
                let run_after = self
                    .put_back_waiting(job, worker, build, poll, reason)
                    .await?;
                Ok(ReconcileOutcome::Waiting { run_after })
            }
            Err(error @ Error::LeaseLost(_)) => Err(error),
            Err(Error::ImageImport(nephos_prov_image::import::Error::ReadOnly)) => {
                let run_after = self.put_back(job.id, worker, RECHECK_AFTER).await?;
                Ok(ReconcileOutcome::Waiting { run_after })
            }
            Err(error) => self.import_failed(job, worker, build, error).await,
        }
    }

    /// Records a failed attempt: logs the cause, keeps `attempts` and
    /// `last_error` on the job, and backs off 60 s, doubling to 30 min. The
    /// tenth consecutive failure settles the import as failed instead.
    pub(super) async fn import_failed(
        &self,
        job: &Job,
        worker: &WorkerId,
        build: Uuid,
        error: Error,
    ) -> Result<ReconcileOutcome> {
        let reason = error_chain(&error);
        let attempt = job.attempts.saturating_add(1);
        tracing::warn!(
            build_id = %build, job_id = %job.id, attempt, max_attempts = IMPORT_MAX_ATTEMPTS,
            error = %reason, "project image import attempt failed"
        );
        if attempt >= IMPORT_MAX_ATTEMPTS
            && self
                .settle_import_failed(job, worker, build, &reason)
                .await?
        {
            tracing::warn!(
                build_id = %build, job_id = %job.id, attempt, error = %reason,
                "project image import failed after its retry budget; no more retries"
            );
            return Ok(ReconcileOutcome::Errored { reason });
        }
        // A budget spent while cleanup is still pending (a test clone or a
        // transfer the guards will not drop) keeps retrying at the capped
        // backoff until the cleanup can finish.
        let policy =
            RetryPolicy::new(IMPORT_MAX_ATTEMPTS, IMPORT_BACKOFF_BASE, IMPORT_BACKOFF_MAX)?;
        if let Some((attempts, run_after)) = self
            .requeue_failed(job.id, worker, &reason, &policy)
            .await?
        {
            tracing::info!(build_id = %build, attempts, %run_after, "project image import retry scheduled");
        }
        Err(error)
    }

    /// Settles a build whose retry budget is spent: the guarded cleanup marks
    /// it failed, its operations fail with `reason`, and the job goes, in one
    /// transaction. `false` means the cleanup is not finished (the guard keeps
    /// a test clone or transfer), so nothing changed and the job retries.
    async fn settle_import_failed(
        &self,
        job: &Job,
        worker: &WorkerId,
        build: Uuid,
        reason: &str,
    ) -> Result<bool> {
        let mut tx = self.pool.begin().await?;
        if !mark_failed(&mut tx, build).await? {
            tx.rollback().await?;
            return Ok(false);
        }
        sqlx::query(
            "update operations set status = 'failed', finished_at = clock_timestamp(),
                    error_message = $3
             where status in ('queued', 'running', 'waiting')
               and (id = $1 or image_build_id = $2)",
        )
        .bind(job.operation_id)
        .bind(build)
        .bind(error_text(reason))
        .execute(&mut *tx)
        .await?;
        let removed = sqlx::query("delete from jobs where id = $1 and lease_owner = $2")
            .bind(job.id)
            .bind(worker.as_str())
            .execute(&mut *tx)
            .await?;
        if removed.rows_affected() == 0 {
            tx.rollback().await?;
            return Err(Error::LeaseLost(job.id));
        }
        tx.commit().await?;
        Ok(true)
    }
}

/// Notes a long legitimate wait at INFO about once per ten minutes of the
/// job's age (polls are a minute apart), and on the first one: cheap and
/// stateless, so a slow copy is visible without a line per poll.
fn log_wait(job: &Job, build: Uuid) {
    let waited = (OffsetDateTime::now_utc() - job.created_at)
        .whole_seconds()
        .max(0);
    let poll = IMPORT_POLL.as_secs() as i64;
    if waited < poll || waited % 600 < poll {
        tracing::info!(build_id = %build, job_id = %job.id, waited_secs = waited, "project image import still in progress");
    }
}
