//! The reconcile loop: for each resource whose `generation !=
//! observed_generation`, run its kind's provider until the spec is applied,
//! record each step with UTC start/end timings, update conditions, and handle
//! `Wait`, errors and child-first deletion.
//!
//! # Operations and retries (ARC-03)
//!
//! A reconcile job names the operation the API created for the write
//! (`jobs.operation_id`). The reconciler *adopts* it: moves it to `running`,
//! records the steps on it and finishes it. Without one (or when it is
//! already finished) it creates its own.
//!
//! - **A re-run reuses the operation.** Each step is committed in one
//!   transaction with the resource's conditions, so after a crash the provider
//!   resumes from the last durable step and the next `seq` is `max(seq) + 1`:
//!   no step is recorded twice.
//! - **A later write is always reconciled.** The worker ends a job with
//!   [`Queue::settle`]: if the job's operation changed, or the resource's
//!   generation moved past the one applied, while it ran, the job stays queued
//!   and is due immediately instead of being deleted.
//! - **A finished run is not run again.** `Step::Error` commits the failed
//!   step, the operation's end and the resource's `error` state together. If
//!   the worker dies before [`Queue::settle`], the re-run sees the failed
//!   operation and reports it without calling the provider or creating a
//!   second operation.
//! - **Repeated waits collapse.** A wait whose reason equals the last step's
//!   updates that step (a `count` in its `detail`) instead of adding a row, so
//!   a provider that waits for hours cannot run `operation_steps.seq`
//!   (`smallint`) out.
//! - **A job that cannot finish fails its operation.** When the retries are
//!   spent or the reaper dead-letters the job, [`Queue`] fails the operation
//!   and moves the resource to `error` in the same transaction that deletes
//!   the job.
//! - **Typed state is checkpointed on the resource.** The kind's typed
//!   `spec` and `status` live in JSONB columns on `resources`
//!   (`0008_engine_spec_status.sql`); the typed adapter rehydrates them before
//!   every provider call and the engine persists the mutated `status` with
//!   each step, so a resume continues from durable typed state.
//! - **Superseded operations finish with the winner.** An operation whose
//!   generation was applied by a later one (the job carries only the newest)
//!   gets the same final status, so none stays `queued`.
//!
//! [`request_reconcile`] is the one way to ask for a reconcile: the API calls
//! it in its write transaction.

use std::time::Duration as StdDuration;

use sqlx::{PgConnection, PgPool, Row};
use time::Duration as TimeDuration;
use time::OffsetDateTime;
use uuid::Uuid;

use super::gate::{ClusterGate, READ_ONLY_REASON, RECHECK_AFTER};
use super::operations::{EngineResource, Operation, OperationStatus, Registry, Step, StepOutcome};
use super::queue::{DEFAULT_CHANNEL, Job, Queue, RetryPolicy, Settle, WorkerId};
use nephos_core::condition::{ConditionStatus, ConditionType};
use nephos_core::resource::Phase;

mod adoption_dispatch;
use self::adoption_dispatch::adoption_pending;
mod backup_reclaim;
mod delete;
mod error;
mod finalize;
mod image_import;
mod import_wait;
use self::error::{Error, Result};
mod run;
mod sql;
mod store;
use self::run::*;
use self::sql::*;

/// How many provider steps a single reconcile may run before giving up.
const MAX_STEPS: u32 = 100;

/// The lease held while a reconcile job runs.
const LEASE: StdDuration = StdDuration::from_secs(60);

/// Why a provider's `Step::Wait` waits when the provider gives no reason.
const PROVIDER_WAIT_REASON: &str = "provider wait";

/// The longest provider wait reason recorded, in characters.
const MAX_WAIT_REASON_CHARS: usize = 200;

/// The reason to record for a provider wait: the provider's own text (cut to
/// [`MAX_WAIT_REASON_CHARS`]), or [`PROVIDER_WAIT_REASON`] when it gave none
/// (or only blanks).
fn provider_wait_reason(reason: Option<String>) -> String {
    match reason {
        Some(reason) if !reason.trim().is_empty() => {
            reason.chars().take(MAX_WAIT_REASON_CHARS).collect()
        }
        _ => PROVIDER_WAIT_REASON.to_owned(),
    }
}

/// The outcome of reconciling one resource.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReconcileOutcome {
    /// The resource is already at spec (`observed_generation = generation`).
    Current,
    /// A `Wait` was recorded and a job re-queued to run at `run_after`.
    Waiting { run_after: OffsetDateTime },
    /// The resource moved to `error` with `reason`.
    Errored { reason: String },
    /// Deletion is in progress: owned children (and the resource) removed.
    Deleting,
}

/// The reconciler: runs a resource's kind provider until the spec is applied.
pub struct Reconciler {
    pool: PgPool,
    queue: Queue,
    registry: Registry,
    image_import: Option<nephos_prov_image::import::ImportWorker>,
    install: Option<nephos_prov_addon::agent_install::InstallWorker>,
    backup_archives: Option<std::sync::Arc<dyn crate::backup_reclaim::BackupArchives>>,
    /// Pauses provider steps while Proxmox has no quorum (NFR-06).
    gate: Option<ClusterGate>,
    /// How long a claimed job is leased; renewed at a third of it while it runs.
    lease: StdDuration,
}

impl Reconciler {
    /// A new reconciler over `pool`, using `queue` to reschedule `Wait` steps
    /// and `registry` to look up providers by kind.
    ///
    /// Providers carry their own context (the services they need) through the
    /// typed [`nephos_core::provider::Provider`] adapter, so the reconciler
    /// itself holds no context.
    pub fn new(pool: PgPool, queue: Queue, registry: Registry) -> Self {
        Self {
            pool,
            queue,
            registry,
            image_import: None,
            install: None,
            backup_archives: None,
            gate: None,
            lease: LEASE,
        }
    }

    /// Leases claimed jobs for `lease` instead of the default 60 s. The lease
    /// is renewed while a job runs, so this bounds how long a dead worker's
    /// job waits for the reaper, not how long a job may run.
    #[must_use]
    pub fn with_lease(mut self, lease: StdDuration) -> Self {
        self.lease = lease;
        self
    }

    /// Pauses every provider step and delete while `gate` says the cluster is
    /// read-only; the job waits (`Wait("cluster is read-only")`) and runs
    /// again on its own once quorum is back.
    #[must_use]
    pub fn with_gate(mut self, gate: ClusterGate) -> Self {
        self.gate = Some(gate);
        self
    }

    /// Installs the worker for add-on installs on running VMs.
    #[must_use]
    pub fn with_install_worker(
        mut self,
        worker: Option<nephos_prov_addon::agent_install::InstallWorker>,
    ) -> Self {
        self.install = worker;
        self
    }

    fn read_only(&self) -> bool {
        self.gate.as_ref().is_some_and(ClusterGate::is_read_only)
    }

    /// The connection pool.
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// The job queue used to reschedule `Wait` steps.
    pub fn queue(&self) -> &Queue {
        &self.queue
    }

    /// The provider registry.
    pub fn registry(&self) -> &Registry {
        &self.registry
    }

    /// Reconciles one resource, creating its own operation.
    ///
    /// Loads the resource, runs its kind's provider until `Done`, `Wait` or
    /// `Error`, records each step with UTC start/end timings, persists
    /// conditions and lifecycle fields, and re-queues a job on `Wait`.
    pub async fn reconcile_resource(&self, resource_id: Uuid) -> Result<ReconcileOutcome> {
        self.reconcile_operation(resource_id, None).await
    }

    /// Reconciles one resource on behalf of `operation_id`, the operation the
    /// API created for the write (`jobs.operation_id`).
    ///
    /// The operation is adopted when it exists, belongs to the resource and is
    /// not finished; otherwise (or with `None`) an unfinished reconcile
    /// operation of the resource is reused, or a new one created. Running this
    /// again for the same operation continues it: no step is recorded twice.
    pub async fn reconcile_operation(
        &self,
        resource_id: Uuid,
        operation_id: Option<Uuid>,
    ) -> Result<ReconcileOutcome> {
        Ok(self
            .reconcile(resource_id, operation_id, false)
            .await?
            .outcome)
    }

    /// Claims the next due reconcile job and reconciles it, completing or
    /// failing the job depending on the outcome.
    ///
    /// The job's `operation_id` is adopted (see [`Reconciler::reconcile_operation`]).
    /// A write that lands while the job runs is not lost: the job stays queued
    /// and is due at once (see [`Queue::settle`]).
    pub async fn run_once(&self) -> Result<Option<ReconcileOutcome>> {
        // Jobs of crashed workers come back here: every worker reaps, and the
        // statement claims each expired row once.
        if let Err(error) = self.queue.reap_expired().await {
            // Not worth losing the claim over: the next call reaps again.
            tracing::warn!(%error, "reaping expired leases failed");
        }
        let worker = WorkerId::generate();
        let Some(job) = self.queue.claim(&worker, self.lease).await? else {
            return Ok(None);
        };
        if job.job_type == crate::project::FINALIZE_JOB {
            return self.run_finalize(&job, &worker).await.map(Some);
        }
        if job.job_type == nephos_prov_image::import::JOB_TYPE {
            return self.run_image_import(&job, &worker).await.map(Some);
        }
        if job.job_type == crate::backup_reclaim::JOB_TYPE {
            return self.run_backup_reclaim(&job, &worker).await.map(Some);
        }
        if job.job_type == nephos_prov_addon::agent_install::JOB_TYPE {
            return self.run_addon_install(&job, &worker).await.map(Some);
        }
        let Some(resource_id) = job.resource_id else {
            let err = Error::ResourceNotFound(job.id.to_string());
            // The queue fails the job's operation too once the budget is spent.
            self.queue
                .fail(job.id, &worker, &err.to_string(), &RetryPolicy::default())
                .await?;
            return Err(err);
        };
        let policy = RetryPolicy::default();
        match self.run_renewing(&job, &worker, resource_id).await {
            Ok(run) => {
                self.queue
                    .settle(
                        &job,
                        &worker,
                        Settle::Succeeded {
                            applied_generation: run.applied_generation,
                        },
                        &policy,
                    )
                    .await?;
                Ok(Some(run.outcome))
            }
            // The lease is gone: another worker may own the job now, so this
            // one neither settles nor fails it.
            Err(err @ Error::LeaseLost(_)) => Err(err),
            Err(err) => {
                // `settle` also fails the operation and moves the resource to
                // `error` when this attempt spends the retry budget, in one
                // transaction.
                self.queue
                    .settle(&job, &worker, Settle::Failed(&err.to_string()), &policy)
                    .await?;
                Err(err)
            }
        }
    }

    /// Runs one add-on install job: installs pending add-ons on a running VM
    /// through the guest agent. `Busy` from the per-VM lease means "retry
    /// later", not a failure — the job is put back and runs again.
    pub(super) async fn run_addon_install(
        &self,
        job: &Job,
        worker: &WorkerId,
    ) -> Result<ReconcileOutcome> {
        let Some(vm_id) = addon_vm_id(&job.dedupe_key) else {
            self.queue.complete(job.id, worker).await?;
            return Ok(ReconcileOutcome::Current);
        };
        let Some(install) = &self.install else {
            self.queue.complete(job.id, worker).await?;
            return Ok(ReconcileOutcome::Current);
        };
        let result = self
            .with_heartbeat(job, worker, async {
                let _report = install.run(vm_id).await.map_err(Error::AddonInstall)?;
                Ok(())
            })
            .await;
        match result {
            Ok(()) => {
                self.queue.complete(job.id, worker).await?;
                Ok(ReconcileOutcome::Current)
            }
            Err(Error::AddonInstall(nephos_prov_addon::agent_install::Error::Busy(_))) => {
                // Busy is "retry later", not a failure: put the job back so it
                // runs again once the lease is free.
                let run_after = self.put_back(job.id, worker, RETRY_AFTER).await?;
                Ok(ReconcileOutcome::Waiting { run_after })
            }
            Err(error) => {
                self.put_back(job.id, worker, StdDuration::from_secs(60))
                    .await?;
                Err(error)
            }
        }
    }
}

/// How long to wait before retrying a Busy add-on install job.
const RETRY_AFTER: StdDuration = StdDuration::from_secs(10);

/// Extracts the VM id from an add-on install dedupe key (`vm_addon_install:{uuid}`).
fn addon_vm_id(key: &str) -> Option<Uuid> {
    let (kind, id) = key.split_once(':')?;
    (kind == nephos_prov_addon::agent_install::JOB_TYPE)
        .then_some(())
        .and_then(|()| Uuid::parse_str(id).ok())
}

pub use sql::{request_delete, request_reconcile};

#[cfg(test)]
mod tests;
