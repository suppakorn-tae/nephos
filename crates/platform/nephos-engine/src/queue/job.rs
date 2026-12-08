//! The values that describe a job and its lifecycle.

use std::fmt;

use time::OffsetDateTime;
use uuid::Uuid;

use super::{Error, Result};

/// A job to enqueue.
///
/// `dedupe_key` is the job's identity in the queue: enqueueing the same key
/// twice keeps one job, so a retried API call or a restarted server cannot
/// queue the same work twice.
#[derive(Clone, Debug)]
pub struct NewJob {
    job_type: String,
    dedupe_key: String,
    resource_id: Option<Uuid>,
    operation_id: Option<Uuid>,
    run_after: Option<OffsetDateTime>,
}

impl NewJob {
    /// A job of `job_type` (for example `reconcile`) with the given dedupe key.
    pub fn new(job_type: impl Into<String>, dedupe_key: impl Into<String>) -> Self {
        Self {
            job_type: job_type.into(),
            dedupe_key: dedupe_key.into(),
            resource_id: None,
            operation_id: None,
            run_after: None,
        }
    }

    /// The resource this job changes. Used for the per-resource lease.
    #[must_use]
    pub fn for_resource(mut self, resource_id: Uuid) -> Self {
        self.resource_id = Some(resource_id);
        self
    }

    /// The operation this job belongs to.
    #[must_use]
    pub fn for_operation(mut self, operation_id: Uuid) -> Self {
        self.operation_id = Some(operation_id);
        self
    }

    /// Do not run before `at` (UTC). The default is now.
    #[must_use]
    pub fn run_after(mut self, at: OffsetDateTime) -> Self {
        self.run_after = Some(at);
        self
    }

    /// The job type.
    pub fn job_type(&self) -> &str {
        &self.job_type
    }

    /// The dedupe key: the job's identity in the queue.
    pub fn dedupe_key(&self) -> &str {
        &self.dedupe_key
    }

    /// The resource this job changes, if any.
    pub fn resource_id(&self) -> Option<Uuid> {
        self.resource_id
    }

    /// The operation this job belongs to, if any.
    pub fn operation_id(&self) -> Option<Uuid> {
        self.operation_id
    }

    /// Do not run before this time, if the caller set one.
    pub fn run_after_at(&self) -> Option<OffsetDateTime> {
        self.run_after
    }

    /// Rejects jobs that could never be identified in the queue.
    pub(super) fn validate(&self) -> Result<()> {
        if self.job_type.is_empty() {
            return Err(Error::EmptyField { field: "job_type" });
        }
        if self.dedupe_key.is_empty() {
            return Err(Error::EmptyField {
                field: "dedupe_key",
            });
        }
        Ok(())
    }
}

/// A job row as read back by the queue.
#[derive(Clone, Debug, PartialEq, Eq, sqlx::FromRow)]
pub struct Job {
    /// UUIDv7 identity (AD-09).
    pub id: Uuid,
    /// Work to do: `reconcile`, `sdn_apply`, `image_track`, ...
    pub job_type: String,
    /// One live job per key.
    pub dedupe_key: String,
    /// The resource this job changes, if any.
    pub resource_id: Option<Uuid>,
    /// The operation this job belongs to, if any.
    pub operation_id: Option<Uuid>,
    /// Not claimable before this UTC time.
    pub run_after: OffsetDateTime,
    /// Attempts made so far, including the one that is running.
    pub attempts: i32,
    /// Why the last attempt failed, if it did.
    pub last_error: Option<String>,
    /// When the job was enqueued (UTC).
    pub created_at: OffsetDateTime,
}

/// The identity of one worker process.
///
/// The lease names its owner, so a restarted worker starts under a new id.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct WorkerId(String);

impl WorkerId {
    /// A worker id, for example `worker-1` from `NEPHOS_WORKERS`.
    pub fn new(id: impl Into<String>) -> Result<Self> {
        let id = id.into();
        if id.is_empty() {
            return Err(Error::EmptyField { field: "worker id" });
        }
        Ok(Self(id))
    }

    /// A random id for a worker that has no configured name: `worker-<uuid>`.
    #[must_use]
    pub fn generate() -> Self {
        Self(format!("worker-{}", Uuid::now_v7()))
    }

    /// The id as stored in `jobs.lease_owner`.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for WorkerId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The outcome of [`Queue::enqueue`](super::Queue::enqueue).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Enqueued {
    /// The job's id.
    pub id: Uuid,
    /// `true` when this call created the job, `false` when the dedupe key was
    /// already queued (a retried enqueue).
    pub created: bool,
}

/// What happened to a failed attempt, see [`Queue::fail`](super::Queue::fail).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailOutcome {
    /// The job is queued again after `retry_in`.
    Requeued {
        /// Attempts made so far.
        attempts: i32,
        /// How long the queue waits before the next attempt.
        retry_in: std::time::Duration,
    },
    /// The retry budget is used up and the job left the queue. The operation
    /// step records the failure (VM-06); the queue only carries work.
    Exhausted {
        /// Attempts made so far.
        attempts: i32,
    },
    /// The worker no longer held the lease, so nothing was changed: the job
    /// was already completed, failed by another attempt, or reaped.
    NotLeased,
}

/// How a worker's attempt ended, for [`Queue::settle`](super::Queue::settle).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Settle<'a> {
    /// The attempt finished its work. `applied_generation` is the resource
    /// generation it applied, when it applies one: a newer generation in the
    /// database means the job must run again.
    Succeeded {
        /// The resource generation this attempt applied.
        applied_generation: Option<u64>,
    },
    /// The attempt failed with this reason; retry with backoff.
    Failed(&'a str),
}

/// What [`Queue::settle`](super::Queue::settle) did with the job.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Settled {
    /// The work was done and the job removed.
    Completed,
    /// A newer request arrived while the job ran: the lease is released and the
    /// job is due now, with a fresh retry budget.
    Rerun,
    /// The attempt failed; see the [`FailOutcome`].
    Failed(FailOutcome),
    /// The worker no longer held the lease, so nothing was changed.
    NotLeased,
}
