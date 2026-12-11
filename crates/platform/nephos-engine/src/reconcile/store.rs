//! Reconciler reads and writes of resources, operations and steps.

use super::*;

impl Reconciler {
    pub(super) async fn load_resource(&self, id: Uuid) -> Result<Option<EngineResource>> {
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

    pub(super) async fn load_conditions(
        &self,
        id: Uuid,
    ) -> Result<Vec<nephos_core::condition::Condition>> {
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

    pub(super) async fn load_children(&self, parent_id: Uuid) -> Result<Vec<Uuid>> {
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
    pub(super) async fn acquire_operation(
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

    pub(super) async fn insert_operation(&self, op: &Operation, action: &str) -> Result<()> {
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
    pub(super) async fn commit_step(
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
                enqueue_step_wait(
                    &mut tx,
                    resource.id,
                    operation_id,
                    run_after,
                    wait_seq,
                    count,
                )
                .await?;
            }
        }
        tx.commit().await?;
        Ok(())
    }

    pub(super) async fn adoption_wait(
        &self,
        resource: Uuid,
        operation: Uuid,
        seq: u32,
        started: OffsetDateTime,
        duration: StdDuration,
        reason: &'static str,
    ) -> Result<ReconcileOutcome> {
        let finished = OffsetDateTime::now_utc();
        let run_after = finished + TimeDuration::try_from(duration).unwrap_or(TimeDuration::ZERO);
        let mut tx = self.pool.begin().await?;
        let (slot, count) = record_wait(&mut tx, operation, seq, started, finished, reason).await?;
        enqueue_step_wait(&mut tx, resource, operation, run_after, slot, count).await?;
        tx.commit().await?;
        Ok(ReconcileOutcome::Waiting { run_after })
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
    pub(super) async fn failed_run(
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
}

pub(super) async fn end_adoption_step(
    conn: &mut PgConnection,
    operation: Uuid,
    seq: u32,
    name: &str,
    started: OffsetDateTime,
    error: Option<&str>,
) -> Result<()> {
    let finished = OffsetDateTime::now_utc();
    let (outcome, status) = match error {
        Some(_) => (StepOutcome::Failed, "failed"),
        None => (StepOutcome::Ok, "succeeded"),
    };
    insert_step(conn, operation, seq, name, started, finished, outcome).await?;
    sqlx::query("update operations set status = $2::op_status, finished_at = $3, error_message = $4 where id = $1")
        .bind(operation).bind(status).bind(finished).bind(error).execute(conn).await?;
    Ok(())
}
