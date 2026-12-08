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
//! - **Superseded operations finish with the winner.** An operation whose
//!   generation was applied by a later one (the job carries only the newest)
//!   gets the same final status, so none stays `queued`.
//!
//! [`request_reconcile`] is the one way to ask for a reconcile: the API calls
//! it in its write transaction.

use std::any::Any;
use std::time::Duration as StdDuration;

use sqlx::{PgConnection, PgPool, Row};
use time::Duration as TimeDuration;
use time::OffsetDateTime;
use uuid::Uuid;

use super::gate::{ClusterGate, READ_ONLY_REASON, RECHECK_AFTER};
use super::operations::{EngineResource, Operation, OperationStatus, Registry, Step, StepOutcome};
use super::queue::{DEFAULT_CHANNEL, FailOutcome, Queue, RetryPolicy, Settle, Settled, WorkerId};
use nephos_core::condition::{ConditionStatus, ConditionType};
use nephos_core::resource::Phase;

mod error;
use self::error::{Error, Result};

/// How many provider steps a single reconcile may run before giving up.
const MAX_STEPS: u32 = 100;

/// The lease held while a reconcile job runs.
const LEASE: StdDuration = StdDuration::from_secs(60);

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
    /// Context handed to every provider call (downcast by the provider).
    ctx: Box<dyn Any + Send + Sync>,
    /// Pauses provider steps while Proxmox has no quorum (NFR-06).
    gate: Option<ClusterGate>,
}

impl Reconciler {
    /// A new reconciler over `pool`, using `queue` to reschedule `Wait` steps
    /// and `registry` to look up providers by kind. `ctx` is handed to every
    /// provider call.
    pub fn new(
        pool: PgPool,
        queue: Queue,
        registry: Registry,
        ctx: impl Any + Send + Sync,
    ) -> Self {
        Self {
            pool,
            queue,
            registry,
            ctx: Box::new(ctx),
            gate: None,
        }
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

        let provider = match self.registry.get(&resource.kind) {
            Some(p) => p,
            None => return Err(Error::ProviderNotRegistered(resource.kind.clone())),
        };

        let (operation_id, mut seq) = self.acquire_operation(&resource, adopt).await?;

        let mut terminal: Option<(OperationStatus, Option<OffsetDateTime>)> = None;
        for _ in 0..MAX_STEPS {
            let step = if self.read_only() {
                tracing::info!(resource = %resource.id, reason = READ_ONLY_REASON, "job waits");
                Step::Wait(RECHECK_AFTER)
            } else {
                provider.reconcile(self.ctx.as_ref(), &mut resource).await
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
                        Tail::Wait(run_after),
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
        let worker = WorkerId::generate();
        let Some(job) = self.queue.claim(&worker, LEASE).await? else {
            return Ok(None);
        };
        let Some(resource_id) = job.resource_id else {
            let err = Error::ResourceNotFound(job.id.to_string());
            self.queue
                .fail(job.id, &worker, &err.to_string(), &RetryPolicy::default())
                .await?;
            return Err(err);
        };
        let policy = RetryPolicy::default();
        match self.reconcile(resource_id, job.operation_id).await {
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
            Err(err) => {
                let settled = self
                    .queue
                    .settle(&job, &worker, Settle::Failed(&err.to_string()), &policy)
                    .await?;
                if let (Settled::Failed(FailOutcome::Exhausted { .. }), Some(operation_id)) =
                    (settled, job.operation_id)
                {
                    // The retry budget is spent: do not leave the API's
                    // operation queued forever.
                    self.fail_operation(operation_id, &err.to_string()).await?;
                }
                Err(err)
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
        tracing::info!(resource = %resource.id, reason = READ_ONLY_REASON, "job waits");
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
            Tail::Wait(run_after),
        )
        .await?;
        Ok(ReconcileOutcome::Waiting { run_after })
    }

    // --- database access -------------------------------------------------

    async fn load_resource(&self, id: Uuid) -> Result<Option<EngineResource>> {
        let row = sqlx::query(
            "select id, project_id, kind, name, parent_id, phase::text as phase, generation,
                    observed_generation, error_reason, error_hint, created_at, updated_at, deleting_at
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
        let adopted: Option<(Uuid,)> = sqlx::query_as(
            "update operations set status = 'running'
             where status in ('queued', 'running', 'waiting')
               and resource_id = $1
               and (id = $2 or (action = 'reconcile' and $2::uuid is null
                                and id = (select id from operations
                                          where resource_id = $1 and action = 'reconcile'
                                            and status in ('queued', 'running', 'waiting')
                                          order by created_at desc, id desc limit 1)))
             returning id",
        )
        .bind(resource.id)
        .bind(adopt)
        .fetch_optional(&self.pool)
        .await?;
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
        update_resource(&mut tx, resource).await?;
        for condition in &resource.conditions {
            upsert_condition(&mut tx, resource.id, condition).await?;
        }
        match tail {
            Tail::Continue => {}
            Tail::Finish(status) => {
                finish_operations(&mut tx, resource, Some(operation_id), status, finished).await?;
            }
            Tail::Wait(run_after) => {
                sqlx::query("update operations set status = 'waiting' where id = $1")
                    .bind(operation_id)
                    .execute(&mut *tx)
                    .await?;
                // The wait job has its own dedupe key: the in-flight
                // `reconcile:{resource}` job is still leased while this runs,
                // and `on conflict do nothing` would drop the wait. The key is
                // per wait step, so a re-run of this step queues it once.
                // It carries the operation, so the resumed run continues it.
                sqlx::query(
                    "insert into jobs (job_type, dedupe_key, resource_id, operation_id, run_after)
                     values ('reconcile', $1, $2, $3, $4)
                     on conflict (dedupe_key) do nothing",
                )
                .bind(format!(
                    "reconcile:wait:{}:{}:{}",
                    resource.id, operation_id, seq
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

    /// Fails an operation whose job ran out of retries.
    async fn fail_operation(&self, operation_id: Uuid, reason: &str) -> Result<()> {
        sqlx::query(
            "update operations set status = 'failed', finished_at = now(), error_message = $2
             where id = $1 and status in ('queued', 'running', 'waiting')",
        )
        .bind(operation_id)
        .bind(reason)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Deletes `resource`'s owned children first (post-order), then the
    /// resource row itself.
    ///
    /// `adopt` is the API's delete operation. The delete step, the operation's
    /// end and the row removal commit together, so a re-run never finds a
    /// finished operation with the resource still there.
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

        let (operation_id, seq) = self.acquire_operation(resource, adopt).await?;
        let mut tx = self.pool.begin().await?;
        insert_step(
            &mut tx,
            operation_id,
            seq,
            "delete",
            now,
            now,
            StepOutcome::Ok,
        )
        .await?;
        // This operation succeeds; every other open one for the resource is
        // moot once it is gone.
        sqlx::query(
            "update operations set status = 'cancelled', finished_at = $3
             where resource_id = $1 and id <> $2 and status in ('queued', 'running', 'waiting')",
        )
        .bind(resource.id)
        .bind(operation_id)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        sqlx::query("update operations set status = 'succeeded', finished_at = $2 where id = $1")
            .bind(operation_id)
            .bind(now)
            .execute(&mut *tx)
            .await?;
        sqlx::query("delete from resources where id = $1")
            .bind(resource.id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(ReconcileOutcome::Deleting)
    }
}

/// What a committed step does besides recording itself.
#[derive(Clone, Copy)]
enum Tail {
    /// More steps follow.
    Continue,
    /// The operation ends with this status.
    Finish(OperationStatus),
    /// The operation waits; a job runs again at this time.
    Wait(OffsetDateTime),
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
    sqlx::query(
        "insert into operation_steps (operation_id, seq, name, started_at, finished_at, outcome)
         values ($1, $2, $3, $4, $5, $6::step_outcome)
         on conflict (operation_id, seq) do nothing",
    )
    .bind(operation_id)
    .bind(seq as i16)
    .bind(name)
    .bind(started_at)
    .bind(finished_at.max(started_at))
    .bind(outcome.to_string())
    .execute(conn)
    .await?;
    Ok(())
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
                error_reason = $3, error_hint = $4, updated_at = now()
         where id = $5",
    )
    .bind(resource.phase.to_string())
    .bind(resource.observed_generation as i64)
    .bind(&resource.error_reason)
    .bind(&resource.error_hint)
    .bind(resource.id)
    .bind(resource.generation as i64)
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
mod tests {
    use super::*;
    use crate::operations::Provider;
    use crate::queue::NewJob;
    use nephos_core::condition::{Condition, ConditionStatus, ConditionType};
    use nephos_core::operation::StepOutcome;
    use nephos_core::resource::Phase;
    use nephos_store::{Database, TestDatabase};
    use std::time::Duration as StdDuration;
    use time::OffsetDateTime;
    use uuid::Uuid;

    /// A migrated test database, or `None` when no test server is reachable.
    async fn test_db() -> Option<(TestDatabase, Database)> {
        let test = match TestDatabase::new().await {
            Ok(t) => t,
            Err(e) => {
                eprintln!("nephos-engine: no test Postgres: {e}");
                return None;
            }
        };
        match Database::connect(test.url()).await {
            Ok(db) => Some((test, db)),
            Err(e) => {
                eprintln!("nephos-engine: cannot migrate test database: {e}");
                None
            }
        }
    }

    fn now() -> OffsetDateTime {
        OffsetDateTime::now_utc()
    }

    /// Inserts a `resource_kinds` row and a `resources` row, returning the id.
    async fn insert_resource(
        pool: &sqlx::PgPool,
        kind: &str,
        generation: i64,
        observed: i64,
        deleting_at: Option<OffsetDateTime>,
    ) -> Uuid {
        sqlx::query(
            "insert into resource_kinds (kind, service, display_name) values ($1, 'test', 'Test') \
             on conflict (kind) do nothing",
        )
        .bind(kind)
        .execute(pool)
        .await
        .expect("insert resource kind");

        let (project,): (Uuid,) =
            sqlx::query_as("insert into projects (name) values ($1) returning id")
                .bind(format!(
                    "p{}",
                    Uuid::now_v7().simple().to_string()[24..].to_owned()
                ))
                .fetch_one(pool)
                .await
                .expect("insert project");

        let (id,): (Uuid,) = sqlx::query_as(
            "insert into resources (project_id, kind, name, generation, observed_generation, deleting_at)
             values ($1, $2, $3, $4, $5, $6) returning id",
        )
        .bind(project)
        .bind(kind)
        .bind(format!("r{}", Uuid::now_v7().simple().to_string()[24..].to_owned()))
        .bind(generation)
        .bind(observed)
        .bind(deleting_at)
        .fetch_one(pool)
        .await
        .expect("insert resource");
        id
    }

    async fn read_resource(pool: &sqlx::PgPool, id: Uuid) -> EngineResource {
        let reconciler = Reconciler::new(pool.clone(), Queue::new(pool), Registry::new(), ());
        reconciler
            .load_resource(id)
            .await
            .expect("load resource")
            .expect("resource exists")
    }

    /// Fake ctx: nothing needed.
    struct Ctx;

    /// Idempotent provider: place → clone → boot → Done. Safe to run twice.
    struct IdempotentProvider;

    #[async_trait::async_trait]
    impl Provider for IdempotentProvider {
        fn kind(&self) -> &str {
            "fake"
        }

        async fn reconcile(&self, _ctx: &dyn Any, resource: &mut EngineResource) -> Step {
            if resource.is_current() {
                return Step::Done;
            }
            if resource
                .condition(&ConditionType::Placed)
                .map(|c| c.status != ConditionStatus::True)
                .unwrap_or(true)
            {
                resource.set_condition(Condition::new(
                    ConditionType::Placed,
                    ConditionStatus::True,
                    resource.generation,
                    now(),
                ));
                return Step::Progress {
                    name: "place",
                    outcome: StepOutcome::Ok,
                };
            }
            if resource
                .condition(&ConditionType::Cloned)
                .map(|c| c.status != ConditionStatus::True)
                .unwrap_or(true)
            {
                resource.set_condition(Condition::new(
                    ConditionType::Cloned,
                    ConditionStatus::True,
                    resource.generation,
                    now(),
                ));
                return Step::Progress {
                    name: "clone",
                    outcome: StepOutcome::Skipped,
                };
            }
            resource.mark_observed();
            resource.set_condition(Condition::new(
                ConditionType::Ready,
                ConditionStatus::True,
                resource.generation,
                now(),
            ));
            resource.phase = Phase::Ready;
            Step::Done
        }
    }

    /// Wait provider: returns Wait once, then Done.
    struct WaitProvider;

    #[async_trait::async_trait]
    impl Provider for WaitProvider {
        fn kind(&self) -> &str {
            "fake"
        }

        async fn reconcile(&self, _ctx: &dyn Any, resource: &mut EngineResource) -> Step {
            if resource.is_current() {
                return Step::Done;
            }
            resource.mark_observed();
            resource.phase = Phase::Ready;
            Step::Wait(StdDuration::from_secs(5))
        }
    }

    /// Error provider: always returns Error.
    struct ErrorProvider;

    #[async_trait::async_trait]
    impl Provider for ErrorProvider {
        fn kind(&self) -> &str {
            "fake"
        }

        async fn reconcile(&self, _ctx: &dyn Any, resource: &mut EngineResource) -> Step {
            resource.set_error("boom", Some("try again".to_owned()));
            Step::Error("boom".to_owned())
        }
    }

    #[tokio::test]
    async fn idempotent_provider_runs_steps_once_each() {
        let Some((_test, db)) = test_db().await else {
            return;
        };
        let pool = db.pool();
        let id = insert_resource(pool, "fake", 2, 0, None).await;

        let registry = {
            let mut r = Registry::new();
            r.register(Box::new(IdempotentProvider));
            r
        };
        let reconciler = Reconciler::new(pool.clone(), Queue::new(pool), registry, Ctx);

        let outcome = reconciler.reconcile_resource(id).await.expect("reconcile");
        match outcome {
            ReconcileOutcome::Current => {}
            other => panic!("expected Current, got {other:?}"),
        }

        let r = read_resource(pool, id).await;
        assert!(r.is_current(), "observed_generation must catch up");
        assert_eq!(r.phase, Phase::Ready);
        assert_eq!(r.error_reason, None);
        assert_eq!(r.error_hint, None);

        // Conditions recorded.
        let ready = r.condition(&ConditionType::Ready).unwrap();
        assert_eq!(ready.status, ConditionStatus::True);
        let placed = r.condition(&ConditionType::Placed).unwrap();
        assert_eq!(placed.status, ConditionStatus::True);

        // Steps recorded in operation_steps.
        let (count,): (i64,) = sqlx::query_as("select count(*) from operation_steps")
            .fetch_one(pool)
            .await
            .expect("count steps");
        assert_eq!(count, 3, "place, clone, ready steps");

        // Running again is a no-op (idempotent).
        let before = r.clone();
        let outcome = reconciler
            .reconcile_resource(id)
            .await
            .expect("reconcile again");
        assert!(matches!(outcome, ReconcileOutcome::Current));
        let after = read_resource(pool, id).await;
        assert_eq!(after, before, "second run changes nothing (ARC-03)");
    }

    #[tokio::test]
    async fn quorum_loss_pauses_the_job_and_it_resumes_on_its_own() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU32, Ordering};

        struct Counting(Arc<AtomicU32>);
        #[async_trait::async_trait]
        impl Provider for Counting {
            fn kind(&self) -> &str {
                "fake"
            }
            async fn reconcile(&self, _ctx: &dyn Any, _resource: &mut EngineResource) -> Step {
                self.0.fetch_add(1, Ordering::SeqCst);
                Step::Done
            }
        }

        let Some((_test, db)) = test_db().await else {
            return;
        };
        let pool = db.pool();
        let id = insert_resource(pool, "fake", 2, 0, None).await;
        let calls = Arc::new(AtomicU32::new(0));
        let gate = ClusterGate::new();
        let mut registry = Registry::new();
        registry.register(Box::new(Counting(calls.clone())));
        let reconciler =
            Reconciler::new(pool.clone(), Queue::new(pool), registry, Ctx).with_gate(gate.clone());

        // No quorum: the job waits, the provider is never called, nothing fails.
        gate.set_quorate(false);
        for _ in 0..2 {
            let outcome = reconciler.reconcile_resource(id).await.expect("reconcile");
            assert!(matches!(outcome, ReconcileOutcome::Waiting { .. }));
        }
        assert_eq!(calls.load(Ordering::SeqCst), 0, "no mutating step ran");
        let r = read_resource(pool, id).await;
        assert!(!r.is_current());
        assert_ne!(r.phase, Phase::Error);

        // Quorum is back: the same resource now reconciles.
        gate.set_quorate(true);
        let outcome = reconciler.reconcile_resource(id).await.expect("reconcile");
        assert!(matches!(outcome, ReconcileOutcome::Current));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(read_resource(pool, id).await.is_current());
    }

    #[tokio::test]
    async fn wait_reschedules_a_future_job() {
        let Some((_test, db)) = test_db().await else {
            return;
        };
        let pool = db.pool();
        let id = insert_resource(pool, "fake", 2, 0, None).await;

        let mut registry = Registry::new();
        registry.register(Box::new(WaitProvider));
        let reconciler = Reconciler::new(pool.clone(), Queue::new(pool), registry, Ctx);

        let outcome = reconciler.reconcile_resource(id).await.expect("reconcile");
        let ReconcileOutcome::Waiting { run_after } = outcome else {
            panic!("expected Waiting, got {outcome:?}");
        };
        assert!(
            run_after > OffsetDateTime::now_utc(),
            "run_after is in the future"
        );

        // A job was enqueued with run_after in the future.
        let (run_after_db,): (Option<OffsetDateTime>,) =
            sqlx::query_as("select run_after from jobs where resource_id = $1")
                .bind(id)
                .fetch_one(pool)
                .await
                .expect("read job");
        assert!(run_after_db.is_some(), "a job was re-queued");
        assert!(
            run_after_db.unwrap() > OffsetDateTime::now_utc(),
            "job run_after is in the future"
        );

        // Resource conditions: Ready condition observed at this generation.
        let r = read_resource(pool, id).await;
        assert!(r.is_current());
        assert_eq!(r.phase, Phase::Ready);
    }

    #[tokio::test]
    async fn wait_dedupe_key_does_not_collide_with_in_flight_job() {
        let Some((_test, db)) = test_db().await else {
            return;
        };
        let pool = db.pool();
        let id = insert_resource(pool, "fake", 2, 0, None).await;

        let mut registry = Registry::new();
        registry.register(Box::new(WaitProvider));
        let reconciler = Reconciler::new(pool.clone(), Queue::new(pool), registry, Ctx);

        // An in-flight reconcile job carries dedupe key `reconcile:{resource_id}`.
        let in_flight = NewJob::new("reconcile", format!("reconcile:{id}")).for_resource(id);
        let enqueued = reconciler
            .queue()
            .enqueue(&in_flight)
            .await
            .expect("enqueue");
        assert!(enqueued.created, "the in-flight job is created");

        // The provider returns Wait, so the reconciler re-queues a wait job.
        let outcome = reconciler.reconcile_resource(id).await.expect("reconcile");
        let ReconcileOutcome::Waiting { .. } = outcome else {
            panic!("expected Waiting, got {outcome:?}");
        };

        // The wait job got its own dedupe key `reconcile:wait:{id}:{op}` instead
        // of colliding with the in-flight `reconcile:{id}` job: both jobs live.
        let (count,): (i64,) = sqlx::query_as("select count(*) from jobs")
            .fetch_one(pool)
            .await
            .expect("count jobs");
        assert_eq!(count, 2, "in-flight job plus the wait job");

        // The pre-enqueued job survives untouched.
        let (key,): (String,) = sqlx::query_as("select dedupe_key from jobs where dedupe_key = $1")
            .bind(format!("reconcile:{id}"))
            .fetch_one(pool)
            .await
            .expect("read in-flight job");
        assert_eq!(key, format!("reconcile:{id}"));

        // The wait job has its own key.
        let (wait_count,): (i64,) =
            sqlx::query_as("select count(*) from jobs where dedupe_key like $1")
                .bind("reconcile:wait:%")
                .fetch_one(pool)
                .await
                .expect("count wait jobs");
        assert_eq!(wait_count, 1, "a wait job with its own dedupe key");
    }

    #[tokio::test]
    async fn error_moves_resource_to_error_phase() {
        let Some((_test, db)) = test_db().await else {
            return;
        };
        let pool = db.pool();
        let id = insert_resource(pool, "fake", 2, 0, None).await;

        let mut registry = Registry::new();
        registry.register(Box::new(ErrorProvider));
        let reconciler = Reconciler::new(pool.clone(), Queue::new(pool), registry, Ctx);

        let outcome = reconciler.reconcile_resource(id).await.expect("reconcile");
        let ReconcileOutcome::Errored { reason } = outcome else {
            panic!("expected Errored, got {outcome:?}");
        };
        assert_eq!(reason, "boom");

        let r = read_resource(pool, id).await;
        assert_eq!(r.phase, Phase::Error);
        assert_eq!(r.error_reason.as_deref(), Some("boom"));

        // A failed step was recorded.
        let (outcome,): (Option<String>,) = sqlx::query_as(
            "select outcome::text from operation_steps where operation_id in (select id from operations where resource_id = $1)",
        )
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("read step");
        assert_eq!(outcome.as_deref(), Some("failed"));
    }

    #[tokio::test]
    async fn delete_removes_owned_children_first() {
        let Some((_test, db)) = test_db().await else {
            return;
        };
        let pool = db.pool();
        let now = now();

        // Parent resource, marked for deletion.
        let parent_id = insert_resource(pool, "fake", 1, 1, Some(now)).await;
        // Two children.
        let child1 = insert_resource(pool, "fake", 1, 1, None).await;
        let child2 = insert_resource(pool, "fake", 1, 1, None).await;
        // Link children to parent.
        sqlx::query("update resources set parent_id = $1 where id = $2")
            .bind(parent_id)
            .bind(child1)
            .execute(pool)
            .await
            .expect("link child1");
        sqlx::query("update resources set parent_id = $1 where id = $2")
            .bind(parent_id)
            .bind(child2)
            .execute(pool)
            .await
            .expect("link child2");

        let mut registry = Registry::new();
        registry.register(Box::new(IdempotentProvider));
        let reconciler = Reconciler::new(pool.clone(), Queue::new(pool), registry, Ctx);

        // Record the parent's name before deletion: deleting a resource nulls
        // `operations.resource_id` (ON DELETE SET NULL), so the delete
        // operation is identified afterwards by its copied `resource_name`.
        let (parent_name,): (String,) = sqlx::query_as("select name from resources where id = $1")
            .bind(parent_id)
            .fetch_one(pool)
            .await
            .expect("read parent name");

        let outcome = reconciler
            .reconcile_resource(parent_id)
            .await
            .expect("reconcile");
        assert!(matches!(outcome, ReconcileOutcome::Deleting));

        // Children gone first.
        for id in [child1, child2] {
            let exists: (bool,) =
                sqlx::query_as("select exists(select 1 from resources where id = $1)")
                    .bind(id)
                    .fetch_one(pool)
                    .await
                    .expect("check child");
            assert!(!exists.0, "child {id} removed");
        }
        // Parent gone too.
        let exists: (bool,) =
            sqlx::query_as("select exists(select 1 from resources where id = $1)")
                .bind(parent_id)
                .fetch_one(pool)
                .await
                .expect("check parent");
        assert!(!exists.0, "parent removed");

        // A delete operation with a delete step was recorded.
        // `operations.resource_id` is nulled when the resource row is deleted
        // (ON DELETE SET NULL), so identify the parent's operation by its
        // copied `resource_name`.
        let (op_count,): (i64,) = sqlx::query_as(
            "select count(*) from operations where resource_name = $1 and action = 'reconcile'",
        )
        .bind(&parent_name)
        .fetch_one(pool)
        .await
        .expect("count operations");
        assert_eq!(op_count, 1);
        let (step_count,): (i64,) = sqlx::query_as(
            "select count(*) from operation_steps os
                 join operations o on os.operation_id = o.id
                 where os.name = 'delete' and o.resource_name = $1",
        )
        .bind(&parent_name)
        .fetch_one(pool)
        .await
        .expect("count delete steps");
        assert_eq!(step_count, 1);
    }

    #[tokio::test]
    async fn missing_provider_is_an_error() {
        let Some((_test, db)) = test_db().await else {
            return;
        };
        let pool = db.pool();
        let id = insert_resource(pool, "vpc", 2, 0, None).await;

        let reconciler = Reconciler::new(pool.clone(), Queue::new(pool), Registry::new(), Ctx);
        let err = reconciler
            .reconcile_resource(id)
            .await
            .expect_err("no provider");
        assert!(matches!(err, Error::ProviderNotRegistered(_)));
    }

    // --- adopting the API's operation (#164) ------------------------------

    fn registry_of(provider: impl Provider + 'static) -> Registry {
        let mut registry = Registry::new();
        registry.register(Box::new(provider));
        registry
    }

    /// Inserts a queued API-style operation for `resource` at `generation`.
    async fn api_operation(
        pool: &sqlx::PgPool,
        resource: Uuid,
        action: &str,
        generation: i64,
    ) -> Uuid {
        let (id,): (Uuid,) = sqlx::query_as(
            "insert into operations (project_id, resource_id, resource_kind, resource_name, action, target_generation)
             select project_id, id, kind, name, $2, $3 from resources where id = $1 returning id",
        )
        .bind(resource)
        .bind(action)
        .bind(generation)
        .fetch_one(pool)
        .await
        .expect("insert operation");
        id
    }

    /// The API's write: operation plus job in one transaction.
    async fn api_request(pool: &sqlx::PgPool, resource: Uuid, operation: Uuid) {
        let mut tx = pool.begin().await.expect("begin");
        request_reconcile(&mut tx, resource, operation)
            .await
            .expect("request");
        tx.commit().await.expect("commit");
    }

    async fn op_status(pool: &sqlx::PgPool, id: Uuid) -> (String, Option<String>) {
        sqlx::query_as("select status::text, error_message from operations where id = $1")
            .bind(id)
            .fetch_one(pool)
            .await
            .expect("read operation")
    }

    async fn step_names(pool: &sqlx::PgPool, operation: Uuid) -> Vec<String> {
        let rows: Vec<(String,)> =
            sqlx::query_as("select name from operation_steps where operation_id = $1 order by seq")
                .bind(operation)
                .fetch_all(pool)
                .await
                .expect("read steps");
        rows.into_iter().map(|r| r.0).collect()
    }

    async fn operation_count(pool: &sqlx::PgPool) -> i64 {
        let (n,): (i64,) = sqlx::query_as("select count(*) from operations")
            .fetch_one(pool)
            .await
            .expect("count operations");
        n
    }

    #[tokio::test]
    async fn api_operation_is_adopted_and_succeeds() {
        let Some((_test, db)) = test_db().await else {
            return;
        };
        let pool = db.pool();
        let id = insert_resource(pool, "fake", 1, 0, None).await;
        let op = api_operation(pool, id, "create", 1).await;
        api_request(pool, id, op).await;

        let reconciler = Reconciler::new(
            pool.clone(),
            Queue::new(pool),
            registry_of(IdempotentProvider),
            Ctx,
        );
        let outcome = reconciler.run_once().await.expect("run").expect("a job");
        assert_eq!(outcome, ReconcileOutcome::Current);

        assert_eq!(op_status(pool, op).await.0, "succeeded");
        let (finished,): (Option<OffsetDateTime>,) =
            sqlx::query_as("select finished_at from operations where id = $1")
                .bind(op)
                .fetch_one(pool)
                .await
                .expect("finished_at");
        assert!(finished.is_some());
        assert_eq!(step_names(pool, op).await, ["place", "clone", "ready"]);
        assert_eq!(operation_count(pool).await, 1, "no second operation");
        assert!(read_resource(pool, id).await.is_current());
        let jobs: (i64,) = sqlx::query_as("select count(*) from jobs")
            .fetch_one(pool)
            .await
            .expect("jobs");
        assert_eq!(jobs.0, 0, "the job is done");
    }

    #[tokio::test]
    async fn api_operation_fails_with_the_reason() {
        let Some((_test, db)) = test_db().await else {
            return;
        };
        let pool = db.pool();
        let id = insert_resource(pool, "fake", 1, 0, None).await;
        let op = api_operation(pool, id, "create", 1).await;
        api_request(pool, id, op).await;

        let reconciler = Reconciler::new(
            pool.clone(),
            Queue::new(pool),
            registry_of(ErrorProvider),
            Ctx,
        );
        let outcome = reconciler.run_once().await.expect("run").expect("a job");
        assert!(matches!(outcome, ReconcileOutcome::Errored { .. }));
        assert_eq!(
            op_status(pool, op).await,
            ("failed".to_owned(), Some("boom".to_owned()))
        );
        assert_eq!(step_names(pool, op).await, ["reconcile"]);
        assert_eq!(operation_count(pool).await, 1);
    }

    #[tokio::test]
    async fn a_job_without_an_operation_still_gets_one() {
        let Some((_test, db)) = test_db().await else {
            return;
        };
        let pool = db.pool();
        let id = insert_resource(pool, "fake", 1, 0, None).await;
        let reconciler = Reconciler::new(
            pool.clone(),
            Queue::new(pool),
            registry_of(IdempotentProvider),
            Ctx,
        );
        reconciler
            .queue()
            .enqueue(&NewJob::new("reconcile", format!("reconcile:{id}")).for_resource(id))
            .await
            .expect("enqueue");
        reconciler.run_once().await.expect("run").expect("a job");
        assert_eq!(operation_count(pool).await, 1);
        let (status, action): (String, String) =
            sqlx::query_as("select status::text, action from operations")
                .fetch_one(pool)
                .await
                .expect("operation");
        assert_eq!(
            (status.as_str(), action.as_str()),
            ("succeeded", "reconcile")
        );
    }

    /// A re-run of a job whose first run stopped midway (crash after step 0)
    /// continues the same operation: no second operation, no repeated step.
    #[tokio::test]
    async fn a_rerun_continues_the_same_operation_without_duplicate_steps() {
        let Some((_test, db)) = test_db().await else {
            return;
        };
        let pool = db.pool();
        let id = insert_resource(pool, "fake", 1, 0, None).await;
        let op = api_operation(pool, id, "create", 1).await;

        // What the first run left durable: `place` recorded, Placed observed.
        sqlx::query("update operations set status = 'running' where id = $1")
            .bind(op)
            .execute(pool)
            .await
            .expect("running");
        sqlx::query(
            "insert into operation_steps (operation_id, seq, name, started_at, finished_at, outcome)
             values ($1, 0, 'place', now(), now(), 'ok')",
        )
        .bind(op)
        .execute(pool)
        .await
        .expect("step");
        sqlx::query(
            "insert into resource_conditions (resource_id, type, status, observed_generation, last_transition_at)
             values ($1, 'Placed', 'true', 1, now())",
        )
        .bind(id)
        .execute(pool)
        .await
        .expect("condition");

        let reconciler = Reconciler::new(
            pool.clone(),
            Queue::new(pool),
            registry_of(IdempotentProvider),
            Ctx,
        );
        // The retry runs once, then again (a second delivery of the same job).
        for _ in 0..2 {
            api_request(pool, id, op).await;
            reconciler.run_once().await.expect("run").expect("a job");
        }

        assert_eq!(operation_count(pool).await, 1);
        assert_eq!(op_status(pool, op).await.0, "succeeded");
        assert_eq!(step_names(pool, op).await, ["place", "clone", "ready"]);
    }

    /// `Wait` resumes on the same operation, and each wait queues one job.
    #[tokio::test]
    async fn a_wait_resumes_the_same_operation() {
        let Some((_test, db)) = test_db().await else {
            return;
        };
        let pool = db.pool();
        let id = insert_resource(pool, "fake", 1, 0, None).await;
        let op = api_operation(pool, id, "create", 1).await;
        api_request(pool, id, op).await;

        /// Waits once (without observing), then is done.
        struct WaitThenDone;
        #[async_trait::async_trait]
        impl Provider for WaitThenDone {
            fn kind(&self) -> &str {
                "fake"
            }
            async fn reconcile(&self, _ctx: &dyn Any, resource: &mut EngineResource) -> Step {
                if resource.condition(&ConditionType::Placed).is_none() {
                    resource.set_condition(Condition::new(
                        ConditionType::Placed,
                        ConditionStatus::True,
                        resource.generation,
                        now(),
                    ));
                    return Step::Wait(StdDuration::from_secs(30));
                }
                Step::Done
            }
        }
        let reconciler = Reconciler::new(
            pool.clone(),
            Queue::new(pool),
            registry_of(WaitThenDone),
            Ctx,
        );
        let outcome = reconciler.run_once().await.expect("run").expect("a job");
        assert!(matches!(outcome, ReconcileOutcome::Waiting { .. }));
        assert_eq!(op_status(pool, op).await.0, "waiting");
        assert!(
            reconciler.run_once().await.expect("run").is_none(),
            "the wait job is not due yet"
        );

        sqlx::query("update jobs set run_after = now()")
            .execute(pool)
            .await
            .expect("make due");
        let outcome = reconciler.run_once().await.expect("run").expect("a job");
        assert_eq!(outcome, ReconcileOutcome::Current);
        assert_eq!(op_status(pool, op).await.0, "succeeded");
        assert_eq!(step_names(pool, op).await, ["wait", "ready"]);
        assert_eq!(operation_count(pool).await, 1);
    }

    /// The provider writes to the resource through the API's path while the
    /// job is leased, as a user write landing during a run.
    struct WritesDuringRun(sqlx::PgPool);

    #[async_trait::async_trait]
    impl Provider for WritesDuringRun {
        fn kind(&self) -> &str {
            "fake"
        }

        async fn reconcile(&self, _ctx: &dyn Any, resource: &mut EngineResource) -> Step {
            if resource.generation == 1 {
                let pool = self.0.clone();
                let op = api_operation(&pool, resource.id, "update", 2).await;
                sqlx::query(
                    "update resources set generation = 2, phase = 'updating' where id = $1",
                )
                .bind(resource.id)
                .execute(&pool)
                .await
                .expect("bump generation");
                api_request(&pool, resource.id, op).await;
            }
            resource.mark_observed();
            resource.phase = Phase::Ready;
            Step::Done
        }
    }

    #[tokio::test]
    async fn a_write_during_a_run_is_reconciled_afterwards() {
        let Some((_test, db)) = test_db().await else {
            return;
        };
        let pool = db.pool();
        let id = insert_resource(pool, "fake", 1, 0, None).await;
        let first = api_operation(pool, id, "create", 1).await;
        api_request(pool, id, first).await;

        let reconciler = Reconciler::new(
            pool.clone(),
            Queue::new(pool),
            registry_of(WritesDuringRun(pool.clone())),
            Ctx,
        );
        reconciler.run_once().await.expect("run").expect("a job");

        // Generation 1 is applied; generation 2 is not, and its job survived.
        let r = read_resource(pool, id).await;
        assert_eq!((r.generation, r.observed_generation), (2, 1));
        assert_eq!(r.phase, Phase::Updating, "the write's phase is kept");
        assert_eq!(op_status(pool, first).await.0, "succeeded");
        let (jobs, second): (i64, Option<Uuid>) = sqlx::query_as(
            "select count(*), max(operation_id::text)::uuid from jobs where resource_id = $1",
        )
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("job");
        assert_eq!(jobs, 1, "the job was not deleted");
        let second = second.expect("the job carries the new operation");
        assert_eq!(op_status(pool, second).await.0, "queued");

        // It is due at once and the next run applies generation 2.
        reconciler.run_once().await.expect("run").expect("a job");
        let r = read_resource(pool, id).await;
        assert!(r.is_current());
        assert_eq!(r.phase, Phase::Ready);
        assert_eq!(op_status(pool, second).await.0, "succeeded");
        assert!(reconciler.run_once().await.expect("run").is_none());
    }

    /// Generation moved without the job noticing (a writer that does not use
    /// `request_reconcile`): the generation compare still re-runs the job.
    #[tokio::test]
    async fn a_newer_generation_alone_keeps_the_job() {
        let Some((_test, db)) = test_db().await else {
            return;
        };
        let pool = db.pool();
        let id = insert_resource(pool, "fake", 1, 0, None).await;

        struct BumpsSilently(sqlx::PgPool);
        #[async_trait::async_trait]
        impl Provider for BumpsSilently {
            fn kind(&self) -> &str {
                "fake"
            }
            async fn reconcile(&self, _ctx: &dyn Any, resource: &mut EngineResource) -> Step {
                if resource.generation == 1 {
                    let pool = self.0.clone();
                    sqlx::query("update resources set generation = 2 where id = $1")
                        .bind(resource.id)
                        .execute(&pool)
                        .await
                        .expect("bump");
                }
                resource.mark_observed();
                Step::Done
            }
        }
        let reconciler = Reconciler::new(
            pool.clone(),
            Queue::new(pool),
            registry_of(BumpsSilently(pool.clone())),
            Ctx,
        );
        reconciler
            .queue()
            .enqueue(&NewJob::new("reconcile", format!("reconcile:{id}")).for_resource(id))
            .await
            .expect("enqueue");
        reconciler.run_once().await.expect("run").expect("a job");
        reconciler.run_once().await.expect("run").expect("rerun");
        assert!(read_resource(pool, id).await.is_current());
        assert!(reconciler.run_once().await.expect("run").is_none());
    }

    #[tokio::test]
    async fn a_write_resets_the_backoff_of_a_queued_job() {
        let Some((_test, db)) = test_db().await else {
            return;
        };
        let pool = db.pool();
        let id = insert_resource(pool, "fake", 1, 0, None).await;
        let first = api_operation(pool, id, "create", 1).await;
        api_request(pool, id, first).await;

        // The job failed once and waits out a backoff.
        let queue = Queue::new(pool);
        let worker = WorkerId::generate();
        let job = queue
            .claim(&worker, LEASE)
            .await
            .expect("claim")
            .expect("job");
        let failed = queue
            .fail(job.id, &worker, "boom", &RetryPolicy::default())
            .await
            .expect("fail");
        assert!(matches!(failed, FailOutcome::Requeued { .. }));
        assert!(
            queue.claim(&worker, LEASE).await.expect("claim").is_none(),
            "in backoff"
        );

        // A user write does not wait: due now, fresh budget, newest operation.
        let second = api_operation(pool, id, "update", 2).await;
        api_request(pool, id, second).await;
        let (attempts, due, op, error): (i32, bool, Option<Uuid>, Option<String>) = sqlx::query_as(
            "select attempts, run_after <= clock_timestamp(), operation_id, last_error
                 from jobs where resource_id = $1",
        )
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("job");
        assert_eq!((attempts, due, op, error), (0, true, Some(second), None));
        assert!(queue.claim(&worker, LEASE).await.expect("claim").is_some());
    }

    /// The API's job carries only the newest operation; the one it replaced is
    /// finished with it instead of staying `queued`.
    #[tokio::test]
    async fn a_replaced_operation_finishes_with_the_one_that_replaced_it() {
        let Some((_test, db)) = test_db().await else {
            return;
        };
        let pool = db.pool();
        let id = insert_resource(pool, "fake", 2, 0, None).await;
        let a = api_operation(pool, id, "create", 1).await;
        api_request(pool, id, a).await;
        let b = api_operation(pool, id, "update", 2).await;
        api_request(pool, id, b).await;

        let reconciler = Reconciler::new(
            pool.clone(),
            Queue::new(pool),
            registry_of(IdempotentProvider),
            Ctx,
        );
        reconciler.run_once().await.expect("run").expect("a job");
        assert_eq!(op_status(pool, b).await.0, "succeeded");
        assert_eq!(op_status(pool, a).await.0, "succeeded");
        assert_eq!(operation_count(pool).await, 2);
    }

    #[tokio::test]
    async fn a_delete_adopts_the_api_delete_operation() {
        let Some((_test, db)) = test_db().await else {
            return;
        };
        let pool = db.pool();
        let id = insert_resource(pool, "fake", 1, 1, Some(now())).await;
        let stale = api_operation(pool, id, "update", 1).await;
        let op = api_operation(pool, id, "delete", 1).await;
        api_request(pool, id, op).await;

        let reconciler = Reconciler::new(
            pool.clone(),
            Queue::new(pool),
            registry_of(IdempotentProvider),
            Ctx,
        );
        let outcome = reconciler.run_once().await.expect("run").expect("a job");
        assert_eq!(outcome, ReconcileOutcome::Deleting);
        assert_eq!(op_status(pool, op).await.0, "succeeded");
        assert_eq!(step_names(pool, op).await, ["delete"]);
        assert_eq!(op_status(pool, stale).await.0, "cancelled");
        assert_eq!(operation_count(pool).await, 2, "no extra operation");
    }

    #[tokio::test]
    async fn an_exhausted_job_fails_its_operation() {
        let Some((_test, db)) = test_db().await else {
            return;
        };
        let pool = db.pool();
        let id = insert_resource(pool, "vpc", 1, 0, None).await;
        let op = api_operation(pool, id, "create", 1).await;
        api_request(pool, id, op).await;

        // No provider registered: every attempt errors.
        let reconciler = Reconciler::new(pool.clone(), Queue::new(pool), Registry::new(), Ctx);
        let max = RetryPolicy::default().max_attempts();
        for _ in 0..max {
            sqlx::query("update jobs set run_after = now()")
                .execute(pool)
                .await
                .expect("due");
            reconciler.run_once().await.expect_err("no provider");
        }
        let (status, message) = op_status(pool, op).await;
        assert_eq!(status, "failed");
        assert!(message.is_some_and(|m| m.contains("no provider")));
    }
}
