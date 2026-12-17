//! Tracks how long an image import has been waiting and flags a wait that runs past six hours.

use super::*;

/// A wait streak older than this is flagged in `jobs.last_error` and the log.
pub(super) const LONG_WAIT: StdDuration = StdDuration::from_secs(6 * 3600);
/// How often a flagged wait is logged again.
const LONG_WAIT_WARN_EVERY: StdDuration = StdDuration::from_secs(3600);

impl Reconciler {
    /// Releases the lease of an import job that is only waiting, due again in
    /// `after`, with a fresh retry budget. Unlike [`Self::put_back`] it keeps
    /// the streak: `wait_since` is set by the first wait and survives later
    /// ones (a failed attempt clears it, see [`Self::requeue_failed`]).
    ///
    /// Once the streak is older than [`LONG_WAIT`], `last_error` becomes
    /// "waiting for `reason` since `time`" so the wait is queryable, and a
    /// WARN with the build id and the reason is logged about once an hour. A
    /// shorter wait leaves `last_error` empty. The job is never settled
    /// failed here: a long copy may be real. Only while `worker` holds the
    /// lease, so a second call changes nothing.
    pub(super) async fn put_back_waiting(
        &self,
        job: &Job,
        worker: &WorkerId,
        build: Uuid,
        after: StdDuration,
        reason: &str,
    ) -> Result<OffsetDateTime> {
        let row: Option<(OffsetDateTime, OffsetDateTime, bool)> = sqlx::query_as(
            "update jobs set lease_owner = null, lease_expires_at = null,
                 run_after = clock_timestamp() + $3, attempts = 0,
                 wait_since = coalesce(wait_since, now()),
                 last_error = case when coalesce(wait_since, now()) <= now() - $4
                     then 'waiting for ' || $5::text || ' since '
                          || to_char(coalesce(wait_since, now()) at time zone 'UTC',
                                     'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"')
                     end,
                 wait_warned_at = case when coalesce(wait_since, now()) <= now() - $4
                          and (wait_warned_at is null or wait_warned_at <= now() - $6)
                     then now() else wait_warned_at end
             where id = $1 and lease_owner = $2
             returning run_after, wait_since, coalesce(wait_warned_at = now(), false)",
        )
        .bind(job.id)
        .bind(worker.as_str())
        .bind(after)
        .bind(LONG_WAIT)
        .bind(reason)
        .bind(LONG_WAIT_WARN_EVERY)
        .fetch_optional(&self.pool)
        .await?;
        let Some((run_after, since, warn)) = row else {
            return Ok(OffsetDateTime::now_utc()
                + TimeDuration::try_from(after).unwrap_or(TimeDuration::ZERO));
        };
        if warn {
            tracing::warn!(
                build_id = %build, job_id = %job.id, reason,
                waited_secs = (OffsetDateTime::now_utc() - since).whole_seconds().max(0),
                %since, "project image import has been waiting for more than six hours"
            );
        }
        Ok(run_after)
    }
}
