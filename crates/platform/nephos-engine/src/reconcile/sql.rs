//! SQL helpers for the reconciler: steps, waits, conditions, operations.

use super::*;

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

/// Asks for the deletion of `resource_id` in the caller's transaction: marks
/// it deleting, records a `delete` operation by `actor` and queues its
/// reconcile ([`request_reconcile`]). Returns the delete operation, or `None`
/// when the resource does not exist.
///
/// The resource row is locked first, so concurrent requests take turns. A
/// resource already deleting keeps its latest delete operation unless it
/// failed. In that case a new operation queues a retry (ARC-03).
pub async fn request_delete(
    conn: &mut PgConnection,
    resource_id: Uuid,
    actor: Option<Uuid>,
) -> std::result::Result<Option<Uuid>, sqlx::Error> {
    let deleting: Option<bool> = sqlx::query_scalar(
        "select deleting_at is not null from resources where id = $1 for update",
    )
    .bind(resource_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(deleting) = deleting else {
        return Ok(None);
    };
    if adoption_pending(conn, resource_id).await? {
        return Ok(None);
    }
    if deleting {
        let earlier: Option<(Uuid, bool)> = sqlx::query_as(
            "select id, status <> 'failed' from operations where resource_id = $1 and action = 'delete'
             order by created_at desc, id desc limit 1",
        )
        .bind(resource_id)
        .fetch_optional(&mut *conn)
        .await?;
        if let Some((id, true)) = earlier {
            return Ok(Some(id));
        }
    }
    sqlx::query(
        "update resources set phase = 'deleting', deleting_at = coalesce(deleting_at, now()),
                updated_at = now()
         where id = $1",
    )
    .bind(resource_id)
    .execute(&mut *conn)
    .await?;
    // Kind and name are copied so the operation reads well after the row goes (DB-08).
    // The insertion time follows the resource lock order when transactions overlap.
    let operation_id: Uuid = sqlx::query_scalar(
        "insert into operations (project_id, resource_id, resource_kind, resource_name, action,
                                 actor_id, target_generation, created_at)
         select project_id, id, kind, name, 'delete', $2, generation, clock_timestamp()
         from resources where id = $1
         returning id",
    )
    .bind(resource_id)
    .bind(actor)
    .fetch_one(&mut *conn)
    .await?;
    request_reconcile(conn, resource_id, operation_id).await?;
    Ok(Some(operation_id))
}

/// Selects the explicit delete controlling dispatch and its failure, if any.
/// A job carrying a failed delete still reports that failure after a retry
/// was requested. Other jobs see the latest explicit delete.
pub(super) async fn delete_operation_for_dispatch(
    pool: &PgPool,
    resource_id: Uuid,
    operation_id: Option<Uuid>,
) -> Result<Option<(Uuid, Option<String>)>> {
    Ok(sqlx::query_as(
        "select id, case when status = 'failed' then coalesce(error_message, '') end
         from operations where resource_id = $1 and action = 'delete'
         order by (id is not distinct from $2 and status = 'failed') desc,
                  created_at desc, id desc
         limit 1",
    )
    .bind(resource_id)
    .bind(operation_id)
    .fetch_optional(pool)
    .await?)
}

/// Gives each recorded wait its own job while the original job is still leased.
pub(super) async fn enqueue_step_wait(
    conn: &mut PgConnection,
    resource_id: Uuid,
    operation_id: Uuid,
    run_after: OffsetDateTime,
    seq: u32,
    count: i64,
) -> Result<()> {
    sqlx::query("update operations set status = 'waiting' where id = $1")
        .bind(operation_id)
        .execute(&mut *conn)
        .await?;
    sqlx::query(
        "insert into jobs (job_type, dedupe_key, resource_id, operation_id, run_after)
         values ('reconcile', $1, $2, $3, $4) on conflict (dedupe_key) do nothing",
    )
    .bind(format!(
        "reconcile:wait:{resource_id}:{operation_id}:{seq}:{count}"
    ))
    .bind(resource_id)
    .bind(operation_id)
    .bind(run_after)
    .execute(&mut *conn)
    .await?;
    notify(conn).await?;
    Ok(())
}

pub(super) async fn notify(conn: &mut PgConnection) -> std::result::Result<(), sqlx::Error> {
    sqlx::query("select pg_notify($1, '')")
        .bind(DEFAULT_CHANNEL)
        .execute(conn)
        .await?;
    Ok(())
}

pub(super) async fn insert_step(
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
pub(super) async fn insert_step_with(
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
pub(super) async fn record_wait(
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
pub(super) async fn update_resource(
    conn: &mut PgConnection,
    resource: &EngineResource,
) -> Result<()> {
    sqlx::query(
        "update resources set
                phase = case when deleting_at is not null or generation > $6
                             then phase else $1::resource_phase end,
                observed_generation = greatest(observed_generation, $2),
                error_reason = $3, error_hint = $4,
                status = $7, updated_at = now()
         where id = $5",
    )
    .bind(resource.phase.to_string())
    .bind(resource.observed_generation as i64)
    .bind(&resource.error_reason)
    .bind(&resource.error_hint)
    .bind(resource.id)
    .bind(resource.generation as i64)
    .bind(&resource.status)
    .execute(conn)
    .await?;
    Ok(())
}

pub(super) async fn upsert_condition(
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
pub(super) async fn finish_operations(
    conn: &mut PgConnection,
    resource: &EngineResource,
    operation_id: Option<Uuid>,
    status: OperationStatus,
    finished_at: OffsetDateTime,
) -> Result<()> {
    sqlx::query(
        "with finished as (
             update operations o set status = $3::op_status, finished_at = $4,
                    error_message = $5, error_hint = $6,
                    image_build_id = coalesce(o.image_build_id, vm.image_build_id),
                    shape_id = coalesce(o.shape_id, vm.shape_id),
                    host_id = coalesce(o.host_id, vm.host_id)
               from operations candidate
               left join virtual_machines vm on vm.id = candidate.resource_id
                 and candidate.resource_kind = 'vm' and candidate.action = 'create'
              where o.id = candidate.id and o.status in ('queued', 'running', 'waiting')
                and (o.id = $2 or (o.resource_id = $1 and o.action <> 'delete'
                                  and o.target_generation <= $7))
              returning o.id, o.resource_id, o.resource_kind, o.action
         )
         insert into operation_addons (operation_id, addon_id, version)
         select o.id, a.addon_id, a.version from finished o
           join vm_addons a on a.vm_id = o.resource_id
          where o.resource_kind = 'vm' and o.action = 'create'
         on conflict (operation_id, addon_id) do nothing",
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
pub(super) fn phase_from_text(s: &str) -> Phase {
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
pub(super) fn condition_status_from_text(s: &str) -> ConditionStatus {
    match s {
        "true" => ConditionStatus::True,
        "false" => ConditionStatus::False,
        _ => ConditionStatus::Unknown,
    }
}

/// Parses a `resource_conditions.type` text value.
pub(super) fn condition_type_from_text(s: &str) -> ConditionType {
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
