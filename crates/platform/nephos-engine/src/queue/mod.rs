//! The job queue (AD-04): workers claim jobs with `FOR UPDATE SKIP LOCKED`,
//! hold a lease, retry with backoff, and wake on `LISTEN`/`NOTIFY`.
//!
//! PostgreSQL is the queue and the source of truth (ARC-02): a change is
//! stored as a job first and applied from it, so a crashed worker loses
//! nothing — the lease runs out and the job runs again.
//!
//! # Rules
//!
//! - **One worker per job.** [`Queue::claim`] takes the row with
//!   `FOR UPDATE SKIP LOCKED`, so two workers racing for the same job get it
//!   exactly once.
//! - **One job per resource** (ARC-03). The lease is per resource, not per
//!   job: while a job for a resource is leased, no other job for that
//!   resource can be claimed. Jobs for different resources run in parallel.
//! - **A job that cannot finish fails its work.** When [`Queue::fail`] or
//!   [`Queue::settle`] spends the retry budget, or [`Queue::reap_expired`]
//!   dead-letters a job, the same transaction fails the job's operation (or the
//!   resource's open `reconcile` operations when it names none) and moves a
//!   `reconcile` job's resource to `error`.
//! - **Every step is retry-safe.** [`Queue::enqueue`], [`Queue::renew`],
//!   [`Queue::complete`], [`Queue::fail`] and [`Queue::reap_expired`] change
//!   nothing when called a second time with the same input; a step that finds
//!   its lease gone reports that instead of acting twice. [`Queue::claim`] is
//!   the exception by nature: a second call claims a *different* job, never
//!   the same one twice.
//! - **Time is the database's clock.** `run_after`, lease expiry and retry
//!   delays are computed by PostgreSQL, so clock skew between workers cannot
//!   move a deadline (AD-11: UTC everywhere). Deadlines are written and expiry
//!   is checked with `clock_timestamp()` (the statement clock), not `now()`
//!   (the transaction clock): a step that waited on a row lock must not get a
//!   deadline that is already part spent.
//!
//! # Example
//!
//! ```no_run
//! # async fn run(pool: sqlx::PgPool, job: nephos_engine::queue::NewJob) -> Result<(), Box<dyn std::error::Error>> {
//! use nephos_engine::queue::{Queue, RetryPolicy, WorkerId};
//!
//! let queue = Queue::new(&pool);
//! let worker = WorkerId::generate();
//! queue.enqueue(&job).await?;
//!
//! while let Some(job) = queue.claim(&worker, std::time::Duration::from_secs(60)).await? {
//!     match do_the_work(&job).await {
//!         Ok(()) => { queue.complete(job.id, &worker).await?; }
//!         Err(error) => {
//!             queue.fail(job.id, &worker, &error.to_string(), &RetryPolicy::default()).await?;
//!         }
//!     }
//! }
//! #     Ok(())
//! # }
//! # fn do_the_work(_: &nephos_engine::queue::Job) -> impl std::future::Future<Output = Result<(), std::io::Error>> { async { Ok(()) } }
//! ```

mod error;
mod job;
mod retry;
mod wakeup;

#[cfg(test)]
mod tests;

pub use error::{Error, Result};
pub use job::{Enqueued, FailOutcome, Job, NewJob, Settle, Settled, WorkerId};
pub use retry::RetryPolicy;
pub use wakeup::{Listener, Wake};

use std::time::Duration;

use sqlx::postgres::Postgres;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

/// The default `LISTEN`/`NOTIFY` channel of the queue.
pub const DEFAULT_CHANNEL: &str = "nephos_jobs";

/// How many times a job may be requeued by an expired lease (ARC-03, retries
/// are bounded) before the queue dead-letters it. Matches the default
/// [`RetryPolicy::max_attempts`]: a job whose handler keeps crashing the
/// worker is dropped after the same budget an explicit failure would use.
const REAP_DEAD_LETTER_LIMIT: i32 = 10;

/// A reaped job: id, attempts, job type, resource and operation.
type Reaped = (Uuid, i32, String, Option<Uuid>, Option<Uuid>);

/// The connection pool the queue works through.
type Tx<'a> = sqlx::Transaction<'a, Postgres>;

/// A handle on the `jobs` table: the queue every worker claims from. Cheap to
/// clone; every clone talks to the database through the same pool.
#[derive(Clone, Debug)]
pub struct Queue {
    pool: PgPool,
    channel: String,
}

impl Queue {
    /// A queue on the default channel, [`DEFAULT_CHANNEL`].
    pub fn new(pool: &PgPool) -> Self {
        Self {
            pool: pool.clone(),
            channel: DEFAULT_CHANNEL.to_owned(),
        }
    }

    /// A queue that notifies on `channel` instead of the default one.
    ///
    /// The channel must be a plain identifier (1-63 lowercase letters, digits
    /// or `_`), the form `LISTEN` takes.
    pub fn with_channel(pool: &PgPool, channel: impl Into<String>) -> Result<Self> {
        let channel = channel.into();
        Self::validate_channel(&channel)?;
        Ok(Self {
            pool: pool.clone(),
            channel,
        })
    }

    /// The pool, for callers that need a transaction of their own.
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// The channel the queue notifies on.
    pub fn channel(&self) -> &str {
        &self.channel
    }

    /// Subscribes to the queue's wake-ups.
    pub async fn listener(&self) -> Result<Listener> {
        Listener::connect(&self.pool, &self.channel).await
    }

    /// Queues a job, once per dedupe key: returns the new job, or the live
    /// job with the same key (`created` is `false`). Running this twice leaves
    /// one job, so a retried request or a restarted server cannot queue the
    /// same work twice (ARC-03). [`Queue::enqueue_in`] runs the same steps in
    /// the caller's transaction.
    pub async fn enqueue(&self, job: &NewJob) -> Result<Enqueued> {
        let mut tx = self.pool.begin().await?;
        let enqueued = self.enqueue_in(&mut tx, job).await?;
        tx.commit().await?;
        Ok(enqueued)
    }

    /// [`Queue::enqueue`]'s body, in the caller's transaction: nothing is
    /// committed or rolled back here, so the job shares the caller's fate.
    pub async fn enqueue_in(&self, conn: &mut PgConnection, job: &NewJob) -> Result<Enqueued> {
        job.validate()?;
        let (id, created) = loop {
            let inserted: Option<(Uuid,)> = sqlx::query_as(
                "insert into jobs (job_type, dedupe_key, resource_id, operation_id, run_after)
                 values ($1, $2, $3, $4, coalesce($5, now()))
                 on conflict (dedupe_key) do nothing
                 returning id",
            )
            .bind(job.job_type())
            .bind(job.dedupe_key())
            .bind(job.resource_id())
            .bind(job.operation_id())
            .bind(job.run_after_at())
            .fetch_optional(&mut *conn)
            .await?;
            if let Some((id,)) = inserted {
                break (id, true);
            }
            // The key is already queued: that job is the answer. It may be
            // claimed and completed since, so ask rather than assume — a
            // vanishing row restarts the insert (retry-safe: one job).
            if let Some((id,)) = sqlx::query_as("select id from jobs where dedupe_key = $1")
                .bind(job.dedupe_key())
                .fetch_optional(&mut *conn)
                .await?
            {
                break (id, false);
            }
        };
        if created {
            Self::notify(conn, &self.channel).await?;
        }
        Ok(Enqueued { id, created })
    }

    /// Leases the next ready job to `worker` for `lease`, or returns `None`.
    /// Only jobs that are due (`run_after`) and unleased are considered; a job
    /// whose resource is already leased is passed over (ARC-03), as is a row
    /// another worker holds. The lease runs out at the database's
    /// `clock_timestamp() + lease`; [`Queue::renew`] extends it.
    pub async fn claim(&self, worker: &WorkerId, lease: Duration) -> Result<Option<Job>> {
        // Candidates passed over because their resource is busy. Kept across
        // transactions so one claim call cannot loop on the same row.
        let mut skipped: Vec<Uuid> = Vec::new();
        loop {
            let mut tx = self.pool.begin().await?;
            let candidate: Option<(Uuid, Option<Uuid>)> = sqlx::query_as(
                "select id, resource_id from jobs
                 where run_after <= clock_timestamp() and lease_owner is null and id <> all($1)
                 order by run_after, id
                 limit 1
                 for update skip locked",
            )
            .bind(&skipped)
            .fetch_optional(&mut *tx)
            .await?;

            let Some((id, resource_id)) = candidate else {
                tx.rollback().await?;
                return Ok(None);
            };

            if let Some(resource_id) = resource_id
                && !Self::resource_is_free(&mut tx, resource_id, id).await?
            {
                tx.rollback().await?;
                skipped.push(id);
                continue;
            }

            let job: Option<Job> = sqlx::query_as(
                "update jobs set lease_owner = $1, lease_expires_at = clock_timestamp() + $2
                 where id = $3
                 returning id, job_type, dedupe_key, resource_id, operation_id,
                           run_after, attempts, last_error, created_at",
            )
            .bind(worker.as_str())
            .bind(lease)
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
            tx.commit().await?;
            match job {
                Some(job) => return Ok(Some(job)),
                // The row went away between the select and the update: next.
                None => skipped.push(id),
            }
        }
    }

    /// Extends the lease to `clock_timestamp() + lease`, if `worker` still holds it.
    ///
    /// Returns `false` when the lease is gone — completed, failed, reaped or
    /// taken over — and then does not revive it: another worker may own the
    /// job now.
    pub async fn renew(&self, id: Uuid, worker: &WorkerId, lease: Duration) -> Result<bool> {
        let renewed: Option<(Uuid,)> = sqlx::query_as(
            "update jobs set lease_expires_at = clock_timestamp() + $3
             where id = $1 and lease_owner = $2 and lease_expires_at > clock_timestamp()
             returning id",
        )
        .bind(id)
        .bind(worker.as_str())
        .bind(lease)
        .fetch_optional(&self.pool)
        .await?;
        Ok(renewed.is_some())
    }

    /// Removes a finished job.
    ///
    /// Returns whether this worker still held the lease: `false` means the job
    /// was already completed or taken over, and nothing changed.
    pub async fn complete(&self, id: Uuid, worker: &WorkerId) -> Result<bool> {
        let deleted: Option<(Uuid,)> =
            sqlx::query_as("delete from jobs where id = $1 and lease_owner = $2 returning id")
                .bind(id)
                .bind(worker.as_str())
                .fetch_optional(&self.pool)
                .await?;
        Ok(deleted.is_some())
    }

    /// Records a failed attempt: requeues the job after its backoff, or drops
    /// it when the retry budget is spent. The attempt counter moves in the
    /// same statement that clears the lease, and only while `worker` holds it,
    /// so calling this twice for one attempt counts it once and waits no
    /// longer the second time.
    pub async fn fail(
        &self,
        id: Uuid,
        worker: &WorkerId,
        error: &str,
        policy: &RetryPolicy,
    ) -> Result<FailOutcome> {
        let mut tx = self.pool.begin().await?;
        let outcome = Self::fail_in(&mut tx, &self.channel, id, worker, error, policy).await?;
        if matches!(outcome, FailOutcome::NotLeased) {
            tx.rollback().await?;
        } else {
            tx.commit().await?;
        }
        Ok(outcome)
    }

    /// Ends the attempt of a leased reconcile-style job, unless the work
    /// changed while it ran. A request that lands on the job's row while a
    /// worker holds it (the API swaps `operation_id` and resets `run_after`, or
    /// the resource's generation moved past `applied_generation`) must not be
    /// lost and must not wait out a backoff, so under the job's row lock this
    /// compares the job with what the worker `claimed`:
    ///
    /// - changed: the lease is released, the job is due now with a fresh retry
    ///   budget, and the next claim runs it again ([`Settled::Rerun`]);
    /// - unchanged and `result` is [`Settle::Succeeded`]: the job is removed;
    /// - unchanged and `result` is [`Settle::Failed`]: as [`Queue::fail`].
    ///
    /// The API's write locks the same row, so it lands before this check (and
    /// is seen) or after the delete (and queues a new job): no write is lost.
    /// Calling this twice changes nothing the second time
    /// ([`Settled::NotLeased`]).
    pub async fn settle(
        &self,
        claimed: &Job,
        worker: &WorkerId,
        result: Settle<'_>,
        policy: &RetryPolicy,
    ) -> Result<Settled> {
        let mut tx = self.pool.begin().await?;
        let current: Option<(Option<Uuid>,)> = sqlx::query_as(
            "select operation_id from jobs where id = $1 and lease_owner = $2 for update",
        )
        .bind(claimed.id)
        .bind(worker.as_str())
        .fetch_optional(&mut *tx)
        .await?;
        let Some((operation_id,)) = current else {
            tx.rollback().await?;
            return Ok(Settled::NotLeased);
        };

        let mut changed = operation_id != claimed.operation_id;
        if !changed
            && let (Settle::Succeeded { applied_generation }, Some(resource_id)) =
                (&result, claimed.resource_id)
            && let Some(applied) = applied_generation
        {
            changed = sqlx::query_scalar(
                "select exists (select 1 from resources where id = $1 and generation > $2)",
            )
            .bind(resource_id)
            .bind(*applied as i64)
            .fetch_one(&mut *tx)
            .await?;
        }

        if changed {
            sqlx::query(
                "update jobs set lease_owner = null, lease_expires_at = null,
                     run_after = clock_timestamp(), attempts = 0, last_error = null
                 where id = $1",
            )
            .bind(claimed.id)
            .execute(&mut *tx)
            .await?;
            Self::notify(&mut tx, &self.channel).await?;
            tx.commit().await?;
            return Ok(Settled::Rerun);
        }

        match result {
            Settle::Succeeded { .. } => {
                sqlx::query("delete from jobs where id = $1")
                    .bind(claimed.id)
                    .execute(&mut *tx)
                    .await?;
                tx.commit().await?;
                Ok(Settled::Completed)
            }
            Settle::Failed(error) => {
                let outcome =
                    Self::fail_in(&mut tx, &self.channel, claimed.id, worker, error, policy)
                        .await?;
                tx.commit().await?;
                Ok(Settled::Failed(outcome))
            }
        }
    }

    /// The body of [`Queue::fail`], in the caller's transaction.
    async fn fail_in(
        tx: &mut Tx<'_>,
        channel: &str,
        id: Uuid,
        worker: &WorkerId,
        error: &str,
        policy: &RetryPolicy,
    ) -> Result<FailOutcome> {
        let attempts: Option<(i32, String, Option<Uuid>, Option<Uuid>)> = sqlx::query_as(
            "update jobs
             set attempts = attempts + 1, last_error = $3,
                 lease_owner = null, lease_expires_at = null
             where id = $1 and lease_owner = $2
             returning attempts, job_type, resource_id, operation_id",
        )
        .bind(id)
        .bind(worker.as_str())
        .bind(Self::error_text(error))
        .fetch_optional(&mut **tx)
        .await?;

        let Some((attempts, job_type, resource_id, operation_id)) = attempts else {
            return Ok(FailOutcome::NotLeased);
        };
        if attempts >= policy.max_attempts() {
            sqlx::query("delete from jobs where id = $1")
                .bind(id)
                .execute(&mut **tx)
                .await?;
            // Same transaction as the delete: a crash cannot leave the job gone
            // and its operation `running`.
            Self::fail_dead_work(
                tx,
                &job_type,
                resource_id,
                operation_id,
                &Self::error_text(error),
            )
            .await?;
            return Ok(FailOutcome::Exhausted { attempts });
        }

        let retry_in = policy.delay(id, attempts);
        sqlx::query("update jobs set run_after = clock_timestamp() + $2 where id = $1")
            .bind(id)
            .bind(retry_in)
            .execute(&mut **tx)
            .await?;
        Self::notify(tx, channel).await?;
        Ok(FailOutcome::Requeued { attempts, retry_in })
    }

    /// Queues again every job whose lease ran out, as when its worker died.
    ///
    /// Returns how many jobs came back. Safe to run on any interval and from
    /// several workers at once: the statement claims each expired row once, so
    /// a second run returns `0`. Each requeue counts as an attempt, so a job
    /// whose handler never completes — it always crashes the worker and lets
    /// the lease run out — is dead-lettered after
    /// [`REAP_DEAD_LETTER_LIMIT`] reaps instead of looping forever.
    pub async fn reap_expired(&self) -> Result<u64> {
        let mut tx = self.pool.begin().await?;
        let reaped: Vec<Reaped> = sqlx::query_as(
            "update jobs
             set lease_owner = null, lease_expires_at = null, run_after = clock_timestamp(),
                 attempts = attempts + 1,
                 last_error = 'lease expired without a completion'
             where lease_owner is not null and lease_expires_at <= clock_timestamp()
             returning id, attempts, job_type, resource_id, operation_id",
        )
        .fetch_all(&mut *tx)
        .await?;
        let mut count = 0u64;
        for (id, attempts, job_type, resource_id, operation_id) in &reaped {
            count += 1;
            if *attempts >= REAP_DEAD_LETTER_LIMIT {
                sqlx::query("delete from jobs where id = $1")
                    .bind(id)
                    .execute(&mut *tx)
                    .await?;
                Self::fail_dead_work(
                    &mut tx,
                    job_type,
                    *resource_id,
                    *operation_id,
                    "lease kept expiring without a completion: the worker crashed on this job",
                )
                .await?;
                tracing::warn!(
                    job_id = %id,
                    attempts,
                    "job dead-lettered: its lease kept expiring without a completion"
                );
            }
        }
        if !reaped.is_empty() {
            Self::notify(&mut tx, &self.channel).await?;
        }
        tx.commit().await?;
        Ok(count)
    }

    /// Ends the work of a job that is gone for good (retries spent, or
    /// dead-lettered by the reaper), in the transaction that deleted it.
    ///
    /// The job's operation fails with `reason`; a job without an operation id
    /// fails the resource's open `reconcile` operations instead (the reconciler
    /// made its own); other job types never sweep by resource. A `reconcile` job also moves a resource that is not at
    /// spec to `error`, so the dashboard shows why nothing happens. Running
    /// this again changes nothing: only open operations and resources not yet
    /// in `error` are touched.
    async fn fail_dead_work(
        tx: &mut Tx<'_>,
        job_type: &str,
        resource_id: Option<Uuid>,
        operation_id: Option<Uuid>,
        reason: &str,
    ) -> Result<()> {
        sqlx::query(
            "update operations set status = 'failed', finished_at = clock_timestamp(),
                    error_message = $3
             where status in ('queued', 'running', 'waiting')
               and (id = $1
                    or ($1::uuid is null and $2::uuid is not null and $4 = 'reconcile'
                        and resource_id = $2 and action = 'reconcile'))",
        )
        .bind(operation_id)
        .bind(resource_id)
        .bind(reason)
        .bind(job_type)
        .execute(&mut **tx)
        .await?;
        if job_type == "reconcile"
            && let Some(resource_id) = resource_id
        {
            sqlx::query(
                "update resources
                 set phase = 'error', error_reason = $2, updated_at = now()
                 where id = $1 and deleting_at is null
                   and observed_generation < generation
                   and (phase <> 'error' or error_reason is distinct from $2)",
            )
            .bind(resource_id)
            .bind(reason)
            .execute(&mut **tx)
            .await?;
        }
        Ok(())
    }

    /// Takes the per-resource claim lock and says whether no job holds the
    /// resource right now. Claims for the same resource serialize on a
    /// transaction-scoped advisory lock; the re-check runs under it in a fresh
    /// statement, so it sees a lease committed by the claim that held the lock
    /// before (a plain `NOT EXISTS` in the selecting statement could miss it in
    /// a concurrent snapshot). A locked resource means "busy": skip it.
    async fn resource_is_free(tx: &mut Tx<'_>, resource_id: Uuid, id: Uuid) -> Result<bool> {
        let locked: bool =
            sqlx::query_scalar("select pg_try_advisory_xact_lock(hashtextextended($1::text, 0))")
                .bind(resource_id.to_string())
                .fetch_one(&mut **tx)
                .await?;
        if !locked {
            return Ok(false);
        }
        let leased: bool = sqlx::query_scalar(
            "select exists (
                 select 1 from jobs
                 where resource_id = $1 and lease_owner is not null and id <> $2
             )",
        )
        .bind(resource_id)
        .bind(id)
        .fetch_one(&mut **tx)
        .await?;
        Ok(!leased)
    }

    /// Keeps `last_error` a reason, not a log dump.
    fn error_text(error: &str) -> String {
        const LIMIT: usize = 1000;
        error.chars().take(LIMIT).collect()
    }

    /// Notifies the queue's waiters, delivered when the transaction commits.
    async fn notify(conn: &mut PgConnection, channel: &str) -> Result<()> {
        sqlx::query("select pg_notify($1, '')")
            .bind(channel)
            .execute(conn)
            .await?;
        Ok(())
    }

    /// Rejects channel names `LISTEN` could not take.
    fn validate_channel(channel: &str) -> Result<()> {
        let plain = !channel.is_empty()
            && channel.len() <= 63
            && channel
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_');
        if plain {
            Ok(())
        } else {
            Err(Error::Channel(channel.to_owned()))
        }
    }
}
