//! Serialize adoption decisions and return their durable operation receipts.

use super::{
    Accepted, AdoptionError, AppState, Caller, DecisionBody, Error, PREPARE_ACTION, Path,
    PathRejection, Uuid, accepted, admission, enqueue, ensure_available,
};

#[derive(Clone, Copy)]
pub(super) enum Decision {
    Confirm,
    Rollback,
}

impl Decision {
    fn name(self) -> &'static str {
        match self {
            Self::Confirm => "confirm",
            Self::Rollback => "rollback",
        }
    }

    fn action(self) -> &'static str {
        match self {
            Self::Confirm => "adoption_confirm",
            Self::Rollback => "adoption_rollback",
        }
    }

    fn allows(self, status: &str, prepared: bool) -> bool {
        match self {
            Self::Confirm => status == "awaiting_confirm" && prepared,
            Self::Rollback => matches!(status, "copying" | "awaiting_confirm" | "failed"),
        }
    }
}

#[derive(sqlx::FromRow)]
struct Adoption {
    project_id: Uuid,
    vm_id: Option<Uuid>,
    status: String,
    source_identity: Option<String>,
    decision: Option<String>,
    prepared: bool,
}

pub(super) async fn decide(
    state: AppState,
    caller: Caller,
    path: Result<Path<Uuid>, PathRejection>,
    body: DecisionBody,
    decision: Decision,
) -> Result<Accepted, AdoptionError> {
    let Path(id) = path.map_err(|_| Error::BadRequest("invalid adoption ID"))?;
    if !body
        .map_err(|_| Error::BadRequest("invalid adoption decision body"))?
        .is_empty()
    {
        return Err(Error::BadRequest("adoption decision requires an empty body").into());
    }
    let pool = state.db().pool();
    // Probe upstream before taking locks. The locked row decides whether the
    // result is needed, so a committed retry still works during an outage.
    let snapshot: Option<bool> = sqlx::query_scalar(
        "select decision is null from adoptions where id = $1 and method = 'full_clone'",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    let available = match snapshot {
        Some(true) => match state.adoption_reader().await {
            Ok(reader) => ensure_available(&state, reader.as_ref()).await,
            Err(error) => Err(error),
        },
        Some(false) => Ok(()),
        None => return Err(AdoptionError::Missing("adoption not found")),
    };
    let mut tx = pool.begin().await?;
    let adoption: Adoption = sqlx::query_as(
        "select a.project_id, a.vm_id, a.status::text, a.source_identity, a.decision,
                (v.pve_task_upid is not null and v.private_ip is not null
                 and a.copy_smbios_uuid is not null and a.copy_vmgenid is not null) as prepared
         from adoptions a left join virtual_machines v on v.id = a.vm_id
         where a.id = $1 and a.method = 'full_clone' for update of a",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(AdoptionError::Missing("adoption not found"))?;
    // Reuse the adoption UUID as the sole decision operation's ID. The
    // operation remains addressable after rollback clears its resource FK.
    if let Some(previous) = adoption.decision {
        if previous != decision.name() {
            return Err(
                Error::Conflict("the opposite adoption decision was already recorded").into(),
            );
        }
        let receipt: Option<Uuid> = sqlx::query_scalar(
            "select id from operations where id = $1 and project_id = $2 and action = $3",
        )
        .bind(id)
        .bind(adoption.project_id)
        .bind(decision.action())
        .fetch_optional(&mut *tx)
        .await?;
        return receipt
            .map(|operation| accepted(id, operation))
            .ok_or_else(|| {
                Error::Conflict("the adoption decision has no operation receipt").into()
            });
    }

    available?;
    if !decision.allows(&adoption.status, adoption.prepared)
        || !adoption
            .source_identity
            .as_deref()
            .is_some_and(admission::valid_identity)
    {
        return Err(Error::Conflict(
            "the adoption cannot accept this decision in its current state",
        )
        .into());
    }
    let vm = adoption
        .vm_id
        .ok_or(Error::Conflict("the pending Virtual Machine is missing"))?;
    sqlx::query("update adoptions set decision = $2 where id = $1")
        .bind(id)
        .bind(decision.name())
        .execute(&mut *tx)
        .await?;
    // Replacing a queued preparation job would otherwise strand its operation.
    sqlx::query(
        "update operations set status = 'cancelled', finished_at = now()
         where resource_id = $1 and action = $2 and status in ('queued', 'waiting')",
    )
    .bind(vm)
    .bind(PREPARE_ACTION)
    .execute(&mut *tx)
    .await?;
    enqueue(&mut tx, vm, id, decision.action(), caller.id()).await?;
    tx.commit().await?;
    Ok(accepted(id, id))
}
