//! The operation read route.

use super::*;

/// `GET /api/operations/{id}` an operation with its steps, for live progress (UX-02).
///
/// Visible to members of the operation's project; an admin action
/// (no project) only to administrators.
#[utoipa::path(
    get,
    path = "/api/operations/{id}",
    tag = "resources",
    params(("id" = Uuid, Path, description = "The operation's id")),
    responses(
        (status = 200, description = "The operation", body = OperationView),
        (status = 401, description = "Not signed in", body = ErrorView),
        (status = 404, description = "No such operation, or not visible", body = ErrorView),
    )
)]
pub async fn get_operation(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<Uuid>,
) -> ApiResult<Json<OperationView>> {
    let pool = state.db().pool();
    let row: Option<OperationRow> = sqlx::query_as(
        "select id, project_id, resource_id, resource_kind, resource_name, action, \
         status::text as status, target_generation, error_message, error_hint, created_at, \
         finished_at from operations where id = $1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    let op = row.ok_or(Error::NotFound)?;
    match op.project_id {
        Some(project) => {
            project_member(pool, &caller, project).await?;
        }
        None if caller.is_admin() => {}
        None => return Err(Error::NotFound.into()),
    }
    let typical_seconds = match op.resource_id {
        Some(vm_id)
            if op.resource_kind == "vm"
                && op.action == "create"
                && matches!(op.status.as_str(), "queued" | "running" | "waiting") =>
        {
            crate::stats::typical_seconds(pool, vm_id).await?
        }
        _ => None,
    };
    let steps = sqlx::query_as(
        "select seq, name, started_at, finished_at, outcome::text as outcome, \
         detail->>'reason' as reason from operation_steps where operation_id = $1 order by seq",
    )
    .bind(id)
    .fetch_all(pool)
    .await?;
    Ok(Json(OperationView {
        id: op.id,
        project_id: op.project_id,
        resource_id: op.resource_id,
        resource_kind: op.resource_kind,
        resource_name: op.resource_name,
        action: op.action,
        status: op.status,
        target_generation: op.target_generation,
        error_message: op.error_message,
        error_hint: op.error_hint,
        created_at: op.created_at,
        finished_at: op.finished_at,
        typical_seconds,
        steps,
    }))
}

#[derive(FromRow)]
struct OperationRow {
    id: Uuid,
    project_id: Option<Uuid>,
    resource_id: Option<Uuid>,
    resource_kind: String,
    resource_name: String,
    action: String,
    status: String,
    target_generation: Option<i64>,
    error_message: Option<String>,
    error_hint: Option<String>,
    created_at: OffsetDateTime,
    finished_at: Option<OffsetDateTime>,
}
