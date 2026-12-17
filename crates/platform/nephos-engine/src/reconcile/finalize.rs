//! Running a project's finalize job: wait while it has resources, then remove the leftovers.

use super::*;
use crate::project::{FINALIZE_EVERY, Finalized, finalize, finalize_project_id};

const FINALIZE_RETRY: StdDuration = StdDuration::from_secs(60);

impl Reconciler {
    /// Runs a claimed `project-finalize:<id>` job.
    ///
    /// While the project still has resources (their provider deletes are
    /// running) the job is put back, due in [`FINALIZE_EVERY`], with a fresh
    /// retry budget; once it has none the leftovers go and the job ends. A
    /// read-only cluster puts it back too (NFR-06). Database errors are logged
    /// and the job is put back in [`FINALIZE_RETRY`]. If the lease cannot be
    /// released, [`Queue::reap_expired`] requeues the job after expiry.
    pub(super) async fn run_finalize(
        &self,
        job: &Job,
        worker: &WorkerId,
    ) -> Result<ReconcileOutcome> {
        let Some(project_id) = finalize_project_id(&job.dedupe_key) else {
            let err = Error::ResourceNotFound(job.dedupe_key.clone());
            self.queue
                .fail(job.id, worker, &err.to_string(), &RetryPolicy::default())
                .await?;
            return Err(err);
        };
        let finalized = if self.read_only() {
            Ok(Finalized::Waiting)
        } else {
            finalize(&self.pool, project_id).await
        };
        match finalized {
            Ok(Finalized::Waiting) => {
                let run_after = self.put_back(job.id, worker, FINALIZE_EVERY).await?;
                Ok(ReconcileOutcome::Waiting { run_after })
            }
            Ok(Finalized::Done) => {
                self.queue.complete(job.id, worker).await?;
                Ok(ReconcileOutcome::Deleting)
            }
            Err(error) => {
                tracing::warn!(%project_id, job_id = %job.id, %error, "project finalization failed; retrying");
                let run_after = self.put_back(job.id, worker, FINALIZE_RETRY).await?;
                Ok(ReconcileOutcome::Waiting { run_after })
            }
        }
    }

    /// Releases the lease of `job_id` and makes it due again in `after`, with
    /// a fresh retry budget: waiting is not a failure. Only while `worker`
    /// holds the lease, so a second call changes nothing.
    pub(super) async fn put_back(
        &self,
        job_id: Uuid,
        worker: &WorkerId,
        after: StdDuration,
    ) -> Result<OffsetDateTime> {
        let run_after: Option<OffsetDateTime> = sqlx::query_scalar(
            "update jobs set lease_owner = null, lease_expires_at = null,
                 run_after = clock_timestamp() + $3, attempts = 0, last_error = null
             where id = $1 and lease_owner = $2
             returning run_after",
        )
        .bind(job_id)
        .bind(worker.as_str())
        .bind(after)
        .fetch_optional(&self.pool)
        .await?;
        Ok(run_after.unwrap_or_else(|| {
            OffsetDateTime::now_utc() + TimeDuration::try_from(after).unwrap_or(TimeDuration::ZERO)
        }))
    }
}

impl Reconciler {
    /// Releases the lease of `job_id` after a failed attempt: counts it, keeps
    /// `error` in `last_error`, and makes the job due after `policy`'s backoff
    /// for that attempt. Unlike [`Self::put_back`] the error is kept, so the
    /// failure stays queryable until a later success removes the job; a
    /// failure also ends any wait streak (`wait_since`). Only
    /// while `worker` holds the lease; `None` means it did not, and nothing
    /// changed. Returns the attempt count and when the job is due.
    pub(super) async fn requeue_failed(
        &self,
        job_id: Uuid,
        worker: &WorkerId,
        error: &str,
        policy: &RetryPolicy,
    ) -> Result<Option<(i32, OffsetDateTime)>> {
        let mut tx = self.pool.begin().await?;
        let attempts: Option<i32> = sqlx::query_scalar(
            "update jobs set attempts = attempts + 1, last_error = $3,
                 wait_since = null, wait_warned_at = null,
                 lease_owner = null, lease_expires_at = null
             where id = $1 and lease_owner = $2
             returning attempts",
        )
        .bind(job_id)
        .bind(worker.as_str())
        .bind(error_text(error))
        .fetch_optional(&mut *tx)
        .await?;
        let Some(attempts) = attempts else {
            tx.rollback().await?;
            return Ok(None);
        };
        let run_after: OffsetDateTime = sqlx::query_scalar(
            "update jobs set run_after = clock_timestamp() + $2 where id = $1 returning run_after",
        )
        .bind(job_id)
        .bind(policy.delay(job_id, attempts))
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Some((attempts, run_after)))
    }
}

/// Keeps a stored error a reason, not a log dump (the queue's own limit).
pub(super) fn error_text(error: &str) -> String {
    error.chars().take(1000).collect()
}
