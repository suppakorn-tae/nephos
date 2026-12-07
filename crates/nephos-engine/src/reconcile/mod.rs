//! The reconcile loop: for each resource whose `generation !=
//! observed_generation`, run its kind's provider until the spec is applied,
//! record each step with UTC start/end timings, update conditions, and handle
//! `Wait`, errors and child-first deletion.

use std::any::Any;
use std::time::Duration as StdDuration;

use sqlx::{PgPool, Row};
use time::Duration as TimeDuration;
use time::OffsetDateTime;
use uuid::Uuid;

use super::operations::{EngineResource, Operation, OperationStatus, Registry, Step, StepOutcome};
use super::queue::{NewJob, Queue, RetryPolicy, WorkerId};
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
        }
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

    /// Reconciles one resource.
    ///
    /// Loads the resource, runs its kind's provider until `Done`, `Wait` or
    /// `Error`, records each step with UTC start/end timings, persists
    /// conditions and lifecycle fields, and re-queues a job on `Wait`.
    pub async fn reconcile_resource(&self, resource_id: Uuid) -> Result<ReconcileOutcome> {
        let mut resource = match self.load_resource(resource_id).await? {
            Some(r) => r,
            None => return Ok(ReconcileOutcome::Current),
        };

        // Deletion: owned children first, then the resource itself (ARC-08).
        if resource.deleting_at.is_some() {
            return self.delete_resource(&mut resource).await;
        }

        if resource.is_current() {
            return Ok(ReconcileOutcome::Current);
        }

        let provider = match self.registry.get(&resource.kind) {
            Some(p) => p,
            None => return Err(Error::ProviderNotRegistered(resource.kind.clone())),
        };

        let now = OffsetDateTime::now_utc();
        let operation_id = Uuid::now_v7();
        let mut operation = Operation::for_resource(operation_id, &resource, now);
        operation.status = OperationStatus::Running;
        self.insert_operation(&operation).await?;

        let mut seq: u32 = 0;
        let mut terminal: Option<(OperationStatus, Option<OffsetDateTime>)> = None;

        for _ in 0..MAX_STEPS {
            let step = provider.reconcile(self.ctx.as_ref(), &mut resource).await;
            let started = OffsetDateTime::now_utc();
            match step {
                Step::Done => {
                    resource.mark_observed();
                    resource.phase = Phase::Ready;
                    resource.clear_error();
                    let finished = OffsetDateTime::now_utc();
                    self.insert_step(
                        operation_id,
                        seq,
                        "ready",
                        started,
                        Some(finished),
                        Some(StepOutcome::Ok),
                    )
                    .await?;
                    terminal = Some((OperationStatus::Succeeded, None));
                    break;
                }
                Step::Progress { name, outcome } => {
                    let finished = OffsetDateTime::now_utc();
                    self.insert_step(
                        operation_id,
                        seq,
                        name,
                        started,
                        Some(finished),
                        Some(outcome),
                    )
                    .await?;
                    seq += 1;
                }
                Step::Wait(duration) => {
                    let run_after = OffsetDateTime::now_utc()
                        + TimeDuration::try_from(duration).unwrap_or(TimeDuration::ZERO);
                    let finished = OffsetDateTime::now_utc();
                    self.insert_step(
                        operation_id,
                        seq,
                        "wait",
                        started,
                        Some(finished),
                        Some(StepOutcome::Ok),
                    )
                    .await?;
                    // The wait job's dedupe key must not collide with the
                    // in-flight reconcile job's `reconcile:{resource_id}` key,
                    // or `on conflict (dedupe_key) do nothing` drops it.
                    // `operation_id` is fresh per `reconcile_resource` call, so
                    // consecutive waits stay distinct.
                    self.queue
                        .enqueue(
                            &NewJob::new(
                                "reconcile",
                                format!("reconcile:wait:{}:{}", resource_id, operation_id),
                            )
                            .for_resource(resource_id)
                            .run_after(run_after),
                        )
                        .await?;
                    terminal = Some((OperationStatus::Waiting, Some(run_after)));
                    break;
                }
                Step::Error(reason) => {
                    resource.set_error(reason.clone(), None);
                    let finished = OffsetDateTime::now_utc();
                    self.insert_step(
                        operation_id,
                        seq,
                        "reconcile",
                        started,
                        Some(finished),
                        Some(StepOutcome::Failed),
                    )
                    .await?;
                    terminal = Some((OperationStatus::Failed, None));
                    break;
                }
            }
        }
        let (status, run_after) = terminal.unwrap_or((OperationStatus::Failed, None));

        self.update_resource(&resource).await?;
        for condition in &resource.conditions {
            self.upsert_condition(resource.id, condition).await?;
        }
        self.finish_operation(operation_id, status, OffsetDateTime::now_utc())
            .await?;

        Ok(match status {
            OperationStatus::Succeeded => ReconcileOutcome::Current,
            OperationStatus::Waiting => ReconcileOutcome::Waiting {
                run_after: run_after.expect("waiting sets run_after"),
            },
            OperationStatus::Failed => ReconcileOutcome::Errored {
                reason: resource.error_reason.unwrap_or_default(),
            },
            _ => ReconcileOutcome::Errored {
                reason: resource.error_reason.unwrap_or_default(),
            },
        })
    }

    /// Claims the next due reconcile job and reconciles it, completing or
    /// failing the job depending on the outcome.
    pub async fn run_once(&self) -> Result<Option<ReconcileOutcome>> {
        let worker = WorkerId::generate();
        let Some(job) = self.queue.claim(&worker, LEASE).await? else {
            return Ok(None);
        };
        let resource_id = job
            .resource_id
            .ok_or_else(|| Error::ResourceNotFound(job.id.to_string()))?;
        let outcome = self.reconcile_resource(resource_id).await;
        match &outcome {
            Ok(_) => {
                self.queue.complete(job.id, &worker).await?;
            }
            Err(err) => {
                let _ = self
                    .queue
                    .fail(job.id, &worker, &err.to_string(), &RetryPolicy::default())
                    .await?;
            }
        }
        Ok(Some(outcome?))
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

    async fn insert_operation(&self, op: &Operation) -> Result<()> {
        sqlx::query(
            "insert into operations (id, project_id, resource_id, resource_kind, resource_name, action, actor_id, status, target_generation, created_at)
             values ($1, $2, $3, $4, $5, $6, $7, $8::op_status, $9, $10)",
        )
        .bind(op.id)
        .bind(op.project_id)
        .bind(op.resource_id)
        .bind(&op.kind)
        .bind(&op.name)
        .bind("reconcile")
        .bind(Option::<Uuid>::None)
        .bind(op.status.to_string())
        .bind(op.target_generation as i64)
        .bind(op.created_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn insert_step(
        &self,
        operation_id: Uuid,
        seq: u32,
        name: &'static str,
        started_at: OffsetDateTime,
        finished_at: Option<OffsetDateTime>,
        outcome: Option<StepOutcome>,
    ) -> Result<()> {
        sqlx::query(
            "insert into operation_steps (operation_id, seq, name, started_at, finished_at, outcome)
             values ($1, $2, $3, $4, $5, $6::step_outcome)",
        )
        .bind(operation_id)
        .bind(seq as i16)
        .bind(name)
        .bind(started_at)
        .bind(finished_at)
        .bind(outcome.map(|o| o.to_string()))
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn update_resource(&self, resource: &EngineResource) -> Result<()> {
        sqlx::query(
            "update resources set phase = $1::resource_phase, observed_generation = $2,
                    error_reason = $3, error_hint = $4, updated_at = now()
             where id = $5",
        )
        .bind(resource.phase.to_string())
        .bind(resource.observed_generation as i64)
        .bind(&resource.error_reason)
        .bind(&resource.error_hint)
        .bind(resource.id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn upsert_condition(
        &self,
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
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn finish_operation(
        &self,
        id: Uuid,
        status: OperationStatus,
        finished_at: OffsetDateTime,
    ) -> Result<()> {
        sqlx::query("update operations set status = $1::op_status, finished_at = $2 where id = $3")
            .bind(status.to_string())
            .bind(finished_at)
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Deletes `resource`'s owned children first (post-order), then the
    /// resource row itself.
    async fn delete_resource(&self, resource: &mut EngineResource) -> Result<ReconcileOutcome> {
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
            Box::pin(self.delete_resource(&mut child)).await?;
        }

        let operation_id = Uuid::now_v7();
        let mut operation = Operation::for_resource(operation_id, resource, now);
        operation.status = OperationStatus::Running;
        self.insert_operation(&operation).await?;
        self.insert_step(
            operation_id,
            0,
            "delete",
            now,
            Some(now),
            Some(StepOutcome::Ok),
        )
        .await?;
        self.finish_operation(operation_id, OperationStatus::Succeeded, now)
            .await?;

        sqlx::query("delete from resources where id = $1")
            .bind(resource.id)
            .execute(&self.pool)
            .await?;
        Ok(ReconcileOutcome::Deleting)
    }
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
}
