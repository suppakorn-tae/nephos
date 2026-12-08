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

mod error;
use self::error::{Error, Result};

/// How many provider steps a single reconcile may run before giving up.
const MAX_STEPS: u32 = 100;

/// The lease held while a reconcile job runs.
const LEASE: StdDuration = StdDuration::from_secs(60);

/// Why a provider's `Step::Wait` waits (the provider gives no reason).
const PROVIDER_WAIT_REASON: &str = "provider wait";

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
        Ok(self.reconcile(resource_id, operation_id).await?.outcome)
    }

    async fn reconcile(&self, resource_id: Uuid, adopt: Option<Uuid>) -> Result<Run> {
        let mut resource = match self.load_resource(resource_id).await? {
            Some(r) => r,
            None => return Ok(Run::new(ReconcileOutcome::Current, None)),
        };
        let applied = Some(resource.generation);

        // Deletion: owned children first, then the resource itself (ARC-08).
        if resource.deleting_at.is_some() {
            if self.read_only() {
                let outcome = self.wait_read_only(&resource, adopt).await?;
                return Ok(Run::new(outcome, None));
            }
            let outcome = self.delete_resource(&mut resource, adopt).await?;
            return Ok(Run::new(outcome, None));
        }

        if resource.is_current() {
            // Nothing to apply; an operation still open for it is satisfied.
            let mut conn = self.pool.acquire().await?;
            finish_operations(
                &mut conn,
                &resource,
                adopt,
                OperationStatus::Succeeded,
                OffsetDateTime::now_utc(),
            )
            .await?;
            return Ok(Run::new(ReconcileOutcome::Current, applied));
        }

        // A run that ended in `Step::Error` already committed everything; a
        // worker that died before `settle` must not call the provider again or
        // open a second operation.
        if let Some(reason) = self.failed_run(&resource, adopt).await? {
            return Ok(Run::new(ReconcileOutcome::Errored { reason }, applied));
        }

        let provider = match self.registry.get(&resource.kind) {
            Some(p) => p,
            None => return Err(Error::ProviderNotRegistered(resource.kind.clone())),
        };

        let (operation_id, mut seq) = self.acquire_operation(&resource, adopt).await?;

        let mut terminal: Option<(OperationStatus, Option<OffsetDateTime>)> = None;
        for _ in 0..MAX_STEPS {
            let (step, wait_reason) = if self.read_only() {
                tracing::debug!(resource = %resource.id, reason = READ_ONLY_REASON, "job waits");
                (Step::Wait(RECHECK_AFTER), READ_ONLY_REASON)
            } else {
                (
                    provider.reconcile(&mut resource).await,
                    PROVIDER_WAIT_REASON,
                )
            };
            let started = OffsetDateTime::now_utc();
            match step {
                Step::Done => {
                    resource.mark_observed();
                    resource.phase = Phase::Ready;
                    resource.clear_error();
                    self.commit_step(
                        &resource,
                        operation_id,
                        seq,
                        "ready",
                        started,
                        StepOutcome::Ok,
                        Tail::Finish(OperationStatus::Succeeded),
                    )
                    .await?;
                    terminal = Some((OperationStatus::Succeeded, None));
                    break;
                }
                Step::Progress { name, outcome } => {
                    self.commit_step(
                        &resource,
                        operation_id,
                        seq,
                        name,
                        started,
                        outcome,
                        Tail::Continue,
                    )
                    .await?;
                    seq += 1;
                }
                Step::Wait(duration) => {
                    let run_after = OffsetDateTime::now_utc()
                        + TimeDuration::try_from(duration).unwrap_or(TimeDuration::ZERO);
                    self.commit_step(
                        &resource,
                        operation_id,
                        seq,
                        "wait",
                        started,
                        StepOutcome::Ok,
                        Tail::Wait(run_after, wait_reason),
                    )
                    .await?;
                    terminal = Some((OperationStatus::Waiting, Some(run_after)));
                    break;
                }
                Step::Error(reason) => {
                    resource.set_error(reason.clone(), None);
                    self.commit_step(
                        &resource,
                        operation_id,
                        seq,
                        "reconcile",
                        started,
                        StepOutcome::Failed,
                        Tail::Finish(OperationStatus::Failed),
                    )
                    .await?;
                    terminal = Some((OperationStatus::Failed, None));
                    break;
                }
            }
        }
        let Some((status, run_after)) = terminal else {
            // The provider never settled: fail the operation instead of
            // leaving it running.
            resource.set_error(Error::TooManySteps(MAX_STEPS as usize).to_string(), None);
            let mut tx = self.pool.begin().await?;
            update_resource(&mut tx, &resource).await?;
            finish_operations(
                &mut tx,
                &resource,
                Some(operation_id),
                OperationStatus::Failed,
                OffsetDateTime::now_utc(),
            )
            .await?;
            tx.commit().await?;
            return Ok(Run::new(
                ReconcileOutcome::Errored {
                    reason: resource.error_reason.unwrap_or_default(),
                },
                applied,
            ));
        };

        let outcome = match status {
            OperationStatus::Succeeded => ReconcileOutcome::Current,
            OperationStatus::Waiting => ReconcileOutcome::Waiting {
                run_after: run_after.unwrap_or_else(OffsetDateTime::now_utc),
            },
            _ => ReconcileOutcome::Errored {
                reason: resource.error_reason.unwrap_or_default(),
            },
        };
        Ok(Run::new(outcome, applied))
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

    /// Runs the reconcile of `job` while a heartbeat task keeps its lease.
    ///
    /// The heartbeat renews at a third of the lease time, in its own task, so
    /// neither a provider that blocks nor the renewal query delays the other.
    /// It gives up when the lease is gone (`renew` says `false`) or when a whole
    /// lease has passed since the last renewal that worked; the run future is
    /// then dropped and [`Error::LeaseLost`] returned. Dropping is safe: each
    /// step is one transaction, and the job's next owner resumes from what is
    /// durable (ARC-03 rule 4: one worker per resource).
    async fn run_renewing(&self, job: &Job, worker: &WorkerId, resource_id: Uuid) -> Result<Run> {
        let (lost_tx, lost_rx) = tokio::sync::oneshot::channel::<()>();
        let heartbeat = tokio::spawn(heartbeat(
            self.queue.clone(),
            job.id,
            worker.clone(),
            self.lease,
            lost_tx,
        ));
        // Aborts the heartbeat however this function ends.
        let _stop = AbortOnDrop(heartbeat);
        tokio::select! {
            result = self.reconcile(resource_id, job.operation_id) => result,
            _ = lost_rx => {
                tracing::warn!(job_id = %job.id, "job lease lost while it ran; run stopped");
                Err(Error::LeaseLost(job.id))
            }
        }
    }

    /// Records a wait on `operation` and re-queues the job, without touching
    /// Proxmox: the cluster is read-only.
    async fn wait_read_only(
        &self,
        resource: &EngineResource,
        adopt: Option<Uuid>,
    ) -> Result<ReconcileOutcome> {
        // The gate holds the delete on purpose, though it only removes rows:
        // while the cluster is read-only nothing changes (NFR-06), and the
        // delete runs with the other paused jobs once quorum is back.
        tracing::debug!(resource = %resource.id, reason = READ_ONLY_REASON, "job waits");
        let (operation_id, seq) = self.acquire_operation(resource, adopt).await?;
        let started = OffsetDateTime::now_utc();
        let run_after =
            started + TimeDuration::try_from(RECHECK_AFTER).unwrap_or(TimeDuration::ZERO);
        self.commit_step(
            resource,
            operation_id,
            seq,
            "wait",
            started,
            StepOutcome::Ok,
            Tail::Wait(run_after, READ_ONLY_REASON),
        )
        .await?;
        Ok(ReconcileOutcome::Waiting { run_after })
    }

    // --- database access -------------------------------------------------

    async fn load_resource(&self, id: Uuid) -> Result<Option<EngineResource>> {
        let row = sqlx::query(
            "select id, project_id, kind, name, parent_id, phase::text as phase, generation,
                    observed_generation, error_reason, error_hint, created_at, updated_at, deleting_at,
                    spec, status
             from resources where id = $1",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let conditions = self.load_conditions(id).await?;
        Ok(Some(EngineResource {
            id: row.get("id"),
            project_id: row.get("project_id"),
            kind: row.get("kind"),
            name: row.get("name"),
            parent_id: row.get("parent_id"),
            phase: phase_from_text(&row.get::<String, _>("phase")),
            generation: row.get::<i64, _>("generation") as u64,
            observed_generation: row.get::<i64, _>("observed_generation") as u64,
            error_reason: row.get("error_reason"),
            error_hint: row.get("error_hint"),
            created_at: row.get("created_at"),
            updated_at: row.get("updated_at"),
            deleting_at: row.get("deleting_at"),
            spec: row.get("spec"),
            status: row.get("status"),
            conditions,
        }))
    }

    async fn load_conditions(&self, id: Uuid) -> Result<Vec<nephos_core::condition::Condition>> {
        let rows = sqlx::query(
            "select type, status::text as status, reason, message, observed_generation, last_transition_at
             from resource_conditions where resource_id = $1",
        )
        .bind(id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|row| nephos_core::condition::Condition {
                kind: condition_type_from_text(&row.get::<String, _>("type")),
                status: condition_status_from_text(&row.get::<String, _>("status")),
                reason: row.get("reason"),
                message: row.get("message"),
                observed_generation: row.get::<i64, _>("observed_generation") as u64,
                last_transition_at: row.get("last_transition_at"),
            })
            .collect())
    }

    async fn load_children(&self, parent_id: Uuid) -> Result<Vec<Uuid>> {
        let rows = sqlx::query("select id from resources where parent_id = $1")
            .bind(parent_id)
            .fetch_all(&self.pool)
            .await?;
        Ok(rows.into_iter().map(|row| row.get("id")).collect())
    }

    /// The operation this run records on, and the `seq` of its next step.
    ///
    /// Adopts `adopt` (the API's operation) or, failing that, reuses the
    /// resource's unfinished reconcile operation (a retry of a run that made its
    /// own), or creates one. Either way the operation moves to `running`.
    async fn acquire_operation(
        &self,
        resource: &EngineResource,
        adopt: Option<Uuid>,
    ) -> Result<(Uuid, u32)> {
        // The operation the job names, when it is still open. A job can carry
        // one that is already finished (a wait job whose operation a later run
        // swept), so fall back to the resource's open `reconcile` operation
        // rather than start a new one.
        let mut adopted: Option<(Uuid,)> = None;
        if let Some(adopt) = adopt {
            adopted = sqlx::query_as(
                "update operations set status = 'running'
                 where status in ('queued', 'running', 'waiting')
                   and resource_id = $1 and id = $2
                 returning id",
            )
            .bind(resource.id)
            .bind(adopt)
            .fetch_optional(&self.pool)
            .await?;
        }
        if adopted.is_none() {
            adopted = sqlx::query_as(
                "update operations set status = 'running'
                 where id = (select id from operations
                             where resource_id = $1 and action = 'reconcile'
                               and status in ('queued', 'running', 'waiting')
                             order by created_at desc, id desc limit 1)
                   and status in ('queued', 'running', 'waiting')
                 returning id",
            )
            .bind(resource.id)
            .fetch_optional(&self.pool)
            .await?;
        }
        let id = match adopted {
            Some((id,)) => id,
            None => {
                let now = OffsetDateTime::now_utc();
                let mut operation = Operation::for_resource(Uuid::now_v7(), resource, now);
                operation.status = OperationStatus::Running;
                self.insert_operation(&operation, "reconcile").await?;
                operation.id
            }
        };
        let (next,): (i32,) = sqlx::query_as(
            "select coalesce(max(seq) + 1, 0)::int from operation_steps where operation_id = $1",
        )
        .bind(id)
        .fetch_one(&self.pool)
        .await?;
        Ok((id, next as u32))
    }

    async fn insert_operation(&self, op: &Operation, action: &str) -> Result<()> {
        sqlx::query(
            "insert into operations (id, project_id, resource_id, resource_kind, resource_name, action, actor_id, status, target_generation, created_at)
             values ($1, $2, $3, $4, $5, $6, $7, $8::op_status, $9, $10)",
        )
        .bind(op.id)
        .bind(op.project_id)
        .bind(op.resource_id)
        .bind(&op.kind)
        .bind(&op.name)
        .bind(action)
        .bind(Option::<Uuid>::None)
        .bind(op.status.to_string())
        .bind(op.target_generation as i64)
        .bind(op.created_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Makes one step durable: the step row, the resource's lifecycle fields
    /// and conditions, and whatever ends the run (`tail`), in one transaction.
    ///
    /// All or nothing, so a crash leaves either the step and the state it
    /// produced, or neither: the re-run does the (idempotent) step again and
    /// records it once, at the same `seq`.
    #[allow(clippy::too_many_arguments)]
    async fn commit_step(
        &self,
        resource: &EngineResource,
        operation_id: Uuid,
        seq: u32,
        name: &'static str,
        started_at: OffsetDateTime,
        outcome: StepOutcome,
        tail: Tail,
    ) -> Result<()> {
        let finished = OffsetDateTime::now_utc();
        let mut tx = self.pool.begin().await?;
        // A wait that repeats the last step's wait updates it; its position and
        // count name the wait job, so each cycle queues exactly one.
        let mut wait_slot = None;
        if let Tail::Wait(_, reason) = tail {
            wait_slot =
                Some(record_wait(&mut tx, operation_id, seq, started_at, finished, reason).await?);
        } else {
            insert_step(
                &mut tx,
                operation_id,
                seq,
                name,
                started_at,
                finished,
                outcome,
            )
            .await?;
        }
        update_resource(&mut tx, resource).await?;
        for condition in &resource.conditions {
            upsert_condition(&mut tx, resource.id, condition).await?;
        }
        match tail {
            Tail::Continue => {}
            Tail::Finish(status) => {
                finish_operations(&mut tx, resource, Some(operation_id), status, finished).await?;
            }
            Tail::Wait(run_after, _) => {
                let (wait_seq, count) = wait_slot.unwrap_or((seq, 1));
                sqlx::query("update operations set status = 'waiting' where id = $1")
                    .bind(operation_id)
                    .execute(&mut *tx)
                    .await?;
                // The wait job has its own dedupe key: the in-flight
                // `reconcile:{resource}` job is still leased while this runs,
                // and `on conflict do nothing` would drop the wait. The key is
                // per wait cycle (step and its repeat count), so a re-run of
                // this step queues it once.
                // It carries the operation, so the resumed run continues it.
                sqlx::query(
                    "insert into jobs (job_type, dedupe_key, resource_id, operation_id, run_after)
                     values ('reconcile', $1, $2, $3, $4)
                     on conflict (dedupe_key) do nothing",
                )
                .bind(format!(
                    "reconcile:wait:{}:{}:{}:{}",
                    resource.id, operation_id, wait_seq, count
                ))
                .bind(resource.id)
                .bind(operation_id)
                .bind(run_after)
                .execute(&mut *tx)
                .await?;
                notify(&mut tx).await?;
            }
        }
        tx.commit().await?;
        Ok(())
    }

    /// The reason of a run that already ended in an error at this generation,
    /// if there is one.
    ///
    /// A run that ends in `Step::Error` commits its failed step, the failed
    /// operation and the resource's `error` phase in one transaction. When the
    /// worker dies before settling the job, the re-run finds that operation —
    /// the one the job names, or the resource's latest `reconcile` one when it
    /// names none — and reports it instead of calling the provider again. A
    /// new write brings a new operation or generation, so it is not held back.
    async fn failed_run(
        &self,
        resource: &EngineResource,
        adopt: Option<Uuid>,
    ) -> Result<Option<String>> {
        if resource.phase != Phase::Error {
            return Ok(None);
        }
        let failed: Option<(Option<String>,)> = sqlx::query_as(
            "select error_message from operations
             where resource_id = $1 and status = 'failed' and target_generation >= $3
               and case when $2::uuid is null
                        then id = (select id from operations
                                   where resource_id = $1 and action = 'reconcile'
                                   order by created_at desc, id desc limit 1)
                        else id = $2 end",
        )
        .bind(resource.id)
        .bind(adopt)
        .bind(resource.generation as i64)
        .fetch_optional(&self.pool)
        .await?;
        Ok(failed.map(|(message,)| {
            message
                .or_else(|| resource.error_reason.clone())
                .unwrap_or_default()
        }))
    }

    /// Deletes `resource`'s owned children first (post-order), then calls the
    /// kind's provider to remove what the resource created in the real world,
    /// and finally removes the resource row.
    ///
    /// `adopt` is the API's delete operation. Children are deleted before
    /// their parent (ARC-08). The provider's `delete` is idempotent (ARC-03):
    /// each step is committed once and a re-run continues from the last
    /// durable step. The delete step, the operation's end and the row removal
    /// commit together, so a re-run never finds a finished operation with the
    /// resource still there.
    async fn delete_resource(
        &self,
        resource: &mut EngineResource,
        adopt: Option<Uuid>,
    ) -> Result<ReconcileOutcome> {
        let now = OffsetDateTime::now_utc();
        let children = self.load_children(resource.id).await?;
        for child_id in children {
            let mut child = self
                .load_resource(child_id)
                .await?
                .ok_or_else(|| Error::ResourceNotFound(child_id.to_string()))?;
            if child.deleting_at.is_none() {
                child.request_deletion(now);
            }
            Box::pin(self.delete_resource(&mut child, None)).await?;
        }

        let provider = match self.registry.get(&resource.kind) {
            Some(p) => p,
            None => return Err(Error::ProviderNotRegistered(resource.kind.clone())),
        };

        let (operation_id, seq) = self.acquire_operation(resource, adopt).await?;
        let started = OffsetDateTime::now_utc();
        let step = provider.delete(resource).await;
        match step {
            Step::Done => {
                let finished = OffsetDateTime::now_utc();
                let mut tx = self.pool.begin().await?;
                insert_step(
                    &mut tx,
                    operation_id,
                    seq,
                    "delete",
                    started,
                    finished,
                    StepOutcome::Ok,
                )
                .await?;
                update_resource(&mut tx, resource).await?;
                for condition in &resource.conditions {
                    upsert_condition(&mut tx, resource.id, condition).await?;
                }
                // This operation succeeds; every other open one for the
                // resource is moot once it is gone.
                sqlx::query(
                    "update operations set status = 'cancelled', finished_at = $3
                     where resource_id = $1 and id <> $2
                       and status in ('queued', 'running', 'waiting')",
                )
                .bind(resource.id)
                .bind(operation_id)
                .bind(finished)
                .execute(&mut *tx)
                .await?;
                sqlx::query(
                    "update operations set status = 'succeeded', finished_at = $2 where id = $1",
                )
                .bind(operation_id)
                .bind(finished)
                .execute(&mut *tx)
                .await?;
                sqlx::query("delete from resources where id = $1")
                    .bind(resource.id)
                    .execute(&mut *tx)
                    .await?;
                tx.commit().await?;
                Ok(ReconcileOutcome::Deleting)
            }
            Step::Progress { name, outcome } => {
                self.commit_step(
                    resource,
                    operation_id,
                    seq,
                    name,
                    started,
                    outcome,
                    Tail::Continue,
                )
                .await?;
                // Continue the delete on a fresh job, due at once.
                self.enqueue_delete(resource.id, operation_id).await?;
                Ok(ReconcileOutcome::Waiting {
                    run_after: OffsetDateTime::now_utc(),
                })
            }
            Step::Wait(duration) => {
                let run_after = OffsetDateTime::now_utc()
                    + TimeDuration::try_from(duration).unwrap_or(TimeDuration::ZERO);
                self.commit_step(
                    resource,
                    operation_id,
                    seq,
                    "wait",
                    started,
                    StepOutcome::Ok,
                    Tail::Wait(run_after, PROVIDER_WAIT_REASON),
                )
                .await?;
                Ok(ReconcileOutcome::Waiting { run_after })
            }
            Step::Error(reason) => {
                resource.set_error(reason.clone(), None);
                let finished = OffsetDateTime::now_utc();
                let mut tx = self.pool.begin().await?;
                insert_step(
                    &mut tx,
                    operation_id,
                    seq,
                    "delete",
                    started,
                    finished,
                    StepOutcome::Failed,
                )
                .await?;
                update_resource(&mut tx, resource).await?;
                sqlx::query(
                    "update operations set status = 'failed', finished_at = $2, error_message = $3
                     where id = $1",
                )
                .bind(operation_id)
                .bind(finished)
                .bind(&reason)
                .execute(&mut *tx)
                .await?;
                tx.commit().await?;
                Ok(ReconcileOutcome::Errored {
                    reason: resource.error_reason.clone().unwrap_or_default(),
                })
            }
        }
    }

    /// Queues a job to continue an in-progress delete, due at once. One job
    /// per resource; re-enqueueing is a no-op (ARC-03).
    async fn enqueue_delete(&self, resource_id: Uuid, operation_id: Uuid) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        sqlx::query(
            "insert into jobs (job_type, dedupe_key, resource_id, operation_id, run_after)
             values ('reconcile', $1, $2, $3, clock_timestamp())
             on conflict (dedupe_key) do nothing",
        )
        .bind(format!("reconcile:delete:{resource_id}"))
        .bind(resource_id)
        .bind(operation_id)
        .execute(&mut *tx)
        .await?;
        notify(&mut tx).await?;
        tx.commit().await?;
        Ok(())
    }
}

/// Stops a task when dropped.
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Renews the lease of `job_id` every `lease / 3`; sends on `lost` and ends
/// when the lease is gone or has gone unrenewed for a whole `lease`.
async fn heartbeat(
    queue: Queue,
    job_id: Uuid,
    worker: WorkerId,
    lease: StdDuration,
    lost: tokio::sync::oneshot::Sender<()>,
) {
    let period = (lease / 3).max(StdDuration::from_millis(10));
    let mut last_renewed = tokio::time::Instant::now();
    loop {
        tokio::time::sleep(period).await;
        let remaining = lease.saturating_sub(last_renewed.elapsed());
        // A renewal that hangs must not outlive the lease it protects.
        match tokio::time::timeout(remaining, queue.renew(job_id, &worker, lease)).await {
            Ok(Ok(true)) => last_renewed = tokio::time::Instant::now(),
            Ok(Ok(false)) => break,
            Ok(Err(error)) => {
                tracing::warn!(%job_id, %error, "lease renewal failed");
                if last_renewed.elapsed() >= lease {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    let _ = lost.send(());
}

/// What a committed step does besides recording itself.
#[derive(Clone, Copy)]
enum Tail {
    /// More steps follow.
    Continue,
    /// The operation ends with this status.
    Finish(OperationStatus),
    /// The operation waits for `reason`; a job runs again at this time.
    Wait(OffsetDateTime, &'static str),
}

/// One run: what happened, and the generation it applied (when it applies one).
struct Run {
    outcome: ReconcileOutcome,
    applied_generation: Option<u64>,
}

impl Run {
    fn new(outcome: ReconcileOutcome, applied_generation: Option<u64>) -> Self {
        Self {
            outcome,
            applied_generation,
        }
    }
}

/// Queues a reconcile of `resource_id` for `operation_id`, in the caller's
/// transaction (the API's write), and wakes the engine on commit.
///
/// One job per resource (`reconcile:{id}`). When one is already queued it keeps
/// its place but takes the newest operation, becomes due now (a write does not
/// wait out a retry backoff) and gets a fresh retry budget. When a worker holds
/// it, the swap of `operation_id` tells that worker, at the end of its attempt,
/// that it must run again ([`Queue::settle`]): the write is not lost.
pub async fn request_reconcile(
    conn: &mut PgConnection,
    resource_id: Uuid,
    operation_id: Uuid,
) -> std::result::Result<(), sqlx::Error> {
    sqlx::query(
        "insert into jobs (job_type, dedupe_key, resource_id, operation_id)
         values ('reconcile', $1, $2, $3)
         on conflict (dedupe_key) do update
         set operation_id = excluded.operation_id,
             run_after = least(jobs.run_after, clock_timestamp()),
             attempts = 0, last_error = null",
    )
    .bind(format!("reconcile:{resource_id}"))
    .bind(resource_id)
    .bind(operation_id)
    .execute(&mut *conn)
    .await?;
    notify(conn).await
}

async fn notify(conn: &mut PgConnection) -> std::result::Result<(), sqlx::Error> {
    sqlx::query("select pg_notify($1, '')")
        .bind(DEFAULT_CHANNEL)
        .execute(conn)
        .await?;
    Ok(())
}

async fn insert_step(
    conn: &mut PgConnection,
    operation_id: Uuid,
    seq: u32,
    name: &str,
    started_at: OffsetDateTime,
    finished_at: OffsetDateTime,
    outcome: StepOutcome,
) -> Result<()> {
    insert_step_with(
        conn,
        operation_id,
        seq,
        name,
        started_at,
        finished_at,
        outcome,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn insert_step_with(
    conn: &mut PgConnection,
    operation_id: Uuid,
    seq: u32,
    name: &str,
    started_at: OffsetDateTime,
    finished_at: OffsetDateTime,
    outcome: StepOutcome,
    detail: Option<String>,
) -> Result<()> {
    // `seq` is a smallint: refuse instead of wrapping around.
    let seq = i16::try_from(seq).map_err(|_| Error::TooManySteps(seq as usize))?;
    sqlx::query(
        "insert into operation_steps (operation_id, seq, name, started_at, finished_at, outcome, detail)
         values ($1, $2, $3, $4, $5, $6::step_outcome, $7::text::jsonb)
         on conflict (operation_id, seq) do nothing",
    )
    .bind(operation_id)
    .bind(seq)
    .bind(name)
    .bind(started_at)
    .bind(finished_at.max(started_at))
    .bind(outcome.to_string())
    .bind(detail)
    .execute(conn)
    .await?;
    Ok(())
}

/// Records a `wait` for `reason` on the operation and returns the `seq` and
/// repeat count of the step that holds it.
///
/// When the operation's last step is already a `wait` for the same reason, that
/// step is extended (its end moves, its `detail.count` grows) and no row is
/// added: a provider that waits for hours stays one step. Otherwise a new step
/// is inserted at `seq`.
async fn record_wait(
    conn: &mut PgConnection,
    operation_id: Uuid,
    seq: u32,
    started_at: OffsetDateTime,
    finished_at: OffsetDateTime,
    reason: &str,
) -> Result<(u32, i64)> {
    let extended: Option<(i16, i64)> = sqlx::query_as(
        "update operation_steps
         set finished_at = greatest(finished_at, $2),
             detail = jsonb_build_object(
                 'reason', $3::text,
                 'count', coalesce((detail->>'count')::bigint, 1) + 1)
         where operation_id = $1 and name = 'wait' and detail->>'reason' = $3
           and seq = (select max(seq) from operation_steps where operation_id = $1)
         returning seq, (detail->>'count')::bigint",
    )
    .bind(operation_id)
    .bind(finished_at)
    .bind(reason)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some((existing, count)) = extended {
        return Ok((existing as u32, count));
    }
    let detail = serde_json::json!({ "reason": reason, "count": 1 }).to_string();
    insert_step_with(
        conn,
        operation_id,
        seq,
        "wait",
        started_at,
        finished_at,
        StepOutcome::Ok,
        Some(detail),
    )
    .await?;
    Ok((seq, 1))
}

/// Writes the lifecycle fields a run owns. A write that landed since the
/// resource was loaded (a newer generation, or a deletion) keeps its phase,
/// and `observed_generation` never moves backwards.
async fn update_resource(conn: &mut PgConnection, resource: &EngineResource) -> Result<()> {
    sqlx::query(
        "update resources set
                phase = case when deleting_at is not null or generation > $6
                             then phase else $1::resource_phase end,
                observed_generation = greatest(observed_generation, $2),
                error_reason = $3, error_hint = $4,
                spec = $7, status = $8, updated_at = now()
         where id = $5",
    )
    .bind(resource.phase.to_string())
    .bind(resource.observed_generation as i64)
    .bind(&resource.error_reason)
    .bind(&resource.error_hint)
    .bind(resource.id)
    .bind(resource.generation as i64)
    .bind(&resource.spec)
    .bind(&resource.status)
    .execute(conn)
    .await?;
    Ok(())
}

async fn upsert_condition(
    conn: &mut PgConnection,
    resource_id: Uuid,
    condition: &nephos_core::condition::Condition,
) -> Result<()> {
    sqlx::query(
        "insert into resource_conditions (resource_id, type, status, reason, message, observed_generation, last_transition_at)
         values ($1, $2, $3::condition_status, $4, $5, $6, $7)
         on conflict (resource_id, type) do update set
             status = excluded.status,
             reason = excluded.reason,
             message = excluded.message,
             observed_generation = excluded.observed_generation,
             last_transition_at = excluded.last_transition_at",
    )
    .bind(resource_id)
    .bind(condition.kind.as_str())
    .bind(condition.status.to_string())
    .bind(&condition.reason)
    .bind(&condition.message)
    .bind(condition.observed_generation as i64)
    .bind(condition.last_transition_at)
    .execute(conn)
    .await?;
    Ok(())
}

/// Ends `operation_id` with `status`, and every other open operation of the
/// resource whose generation this run applied (the job carries only the newest
/// operation, so the ones it replaced would stay `queued` otherwise).
/// Deletions are never swept up by a reconcile. Finishing twice changes nothing.
async fn finish_operations(
    conn: &mut PgConnection,
    resource: &EngineResource,
    operation_id: Option<Uuid>,
    status: OperationStatus,
    finished_at: OffsetDateTime,
) -> Result<()> {
    sqlx::query(
        "update operations set status = $3::op_status, finished_at = $4,
                error_message = $5, error_hint = $6
         where status in ('queued', 'running', 'waiting')
           and (id = $2 or (resource_id = $1 and action <> 'delete' and target_generation <= $7))",
    )
    .bind(resource.id)
    .bind(operation_id)
    .bind(status.to_string())
    .bind(finished_at)
    .bind(match status {
        OperationStatus::Failed => resource.error_reason.as_deref(),
        _ => None,
    })
    .bind(match status {
        OperationStatus::Failed => resource.error_hint.as_deref(),
        _ => None,
    })
    .bind(resource.generation as i64)
    .execute(conn)
    .await?;
    Ok(())
}

/// Parses a `resource_phase` text value.
fn phase_from_text(s: &str) -> Phase {
    match s {
        "pending" => Phase::Pending,
        "provisioning" => Phase::Provisioning,
        "ready" => Phase::Ready,
        "updating" => Phase::Updating,
        "error" => Phase::Error,
        "deleting" => Phase::Deleting,
        _ => Phase::Pending,
    }
}

/// Parses a `condition_status` text value.
fn condition_status_from_text(s: &str) -> ConditionStatus {
    match s {
        "true" => ConditionStatus::True,
        "false" => ConditionStatus::False,
        _ => ConditionStatus::Unknown,
    }
}

/// Parses a `resource_conditions.type` text value.
fn condition_type_from_text(s: &str) -> ConditionType {
    match s {
        "Placed" => ConditionType::Placed,
        "Cloned" => ConditionType::Cloned,
        "Configured" => ConditionType::Configured,
        "Booted" => ConditionType::Booted,
        "Ready" => ConditionType::Ready,
        "SdnApplied" => ConditionType::SdnApplied,
        other => ConditionType::Other(other.to_owned()),
    }
}

#[cfg(test)]
mod tests;
