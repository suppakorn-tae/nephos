//! Running a project's finalize job: wait while it has resources, then remove the leftovers.

use super::*;
use crate::project::{FINALIZE_EVERY, Finalized, finalize, finalize_project_id};

impl Reconciler {
    /// Runs a claimed `project-finalize:<id>` job.
    ///
    /// While the project still has resources (their provider deletes are
    /// running) the job is put back, due in [`FINALIZE_EVERY`], with a fresh
    /// retry budget; once it has none the leftovers go and the job ends. A
    /// read-only cluster puts it back too (NFR-06). Failures use the queue's
    /// retry policy.
    pub(super) async fn run_finalize(
        &self,
        job: &Job,
        worker: &WorkerId,
    ) -> Result<ReconcileOutcome> {
        let policy = RetryPolicy::default();
        let Some(project_id) = finalize_project_id(&job.dedupe_key) else {
            let err = Error::ResourceNotFound(job.dedupe_key.clone());
            self.queue
                .fail(job.id, worker, &err.to_string(), &policy)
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
                let err = Error::from(error);
                self.queue
                    .fail(job.id, worker, &err.to_string(), &policy)
                    .await?;
                Err(err)
            }
        }
    }

    /// Releases the lease of `job_id` and makes it due again in `after`, with
    /// a fresh retry budget: waiting is not a failure. Only while `worker`
    /// holds the lease, so a second call changes nothing.
    async fn put_back(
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
