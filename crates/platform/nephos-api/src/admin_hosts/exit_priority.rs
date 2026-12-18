//! Administrator-only routes to mark a host as an EVPN exit node and set its
//! priority, or to clear the mark (NET-04, NET-12, #1025). Every change is
//! audited in the same transaction and asks each ready VPC to reconcile, so
//! its zone's exit nodes and primary follow the host inventory.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use nephos_store::audit::{self, ActorKind, NewAuditEntry, Outcome};
use nephos_store::hosts;
use serde::Deserialize;
use serde_json::json;
use sqlx::PgConnection;
use utoipa::ToSchema;
use uuid::Uuid;

use super::UpdateHostError;
use crate::AppState;
use crate::auth::{Caller, Error};

/// Path of `PUT` and `DELETE /api/admin/hosts/{id}/exit-priority`.
pub const EXIT_PRIORITY_PATH: &str = "/api/admin/hosts/{id}/exit-priority";

/// The highest priority: the VRRP priority is `255 - exit_priority`, and 0 is not a priority.
const MAX_EXIT_PRIORITY: i16 = 254;

/// Marks a host as an exit node.
#[derive(Debug, Deserialize, ToSchema)]
pub struct SetExitPriorityRequest {
    /// Lower is preferred: the lowest priority is the zones' primary exit node
    /// and the keepalived master. From 0 through 254.
    #[schema(minimum = 0, maximum = 254)]
    pub exit_priority: i16,
}

/// Marks a host as an EVPN exit node with the given priority.
#[utoipa::path(
    put,
    path = "/api/admin/hosts/{id}/exit-priority",
    tag = "admin",
    operation_id = "admin_set_host_exit_priority",
    params(("id" = Uuid, Path, description = "The host to mark")),
    request_body = SetExitPriorityRequest,
    responses(
        (status = 204, description = "The host is an exit node with this priority"),
        (status = 400, description = "The priority is missing or outside 0 through 254", body = crate::auth::ErrorView),
        (status = 401, description = "Not signed in", body = crate::auth::ErrorView),
        (status = 403, description = "Only administrators may change exit priorities", body = crate::auth::ErrorView),
        (status = 404, description = "No host with this id", body = crate::auth::ErrorView),
    )
)]
pub(crate) async fn set_exit_priority(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<Uuid>,
    Json(request): Json<serde_json::Value>,
) -> Result<StatusCode, UpdateHostError> {
    caller.require_admin()?;
    let request: SetExitPriorityRequest = serde_json::from_value(request)
        .map_err(|_| Error::BadRequest("an exit_priority from 0 through 254 is required"))?;
    if !(0..=MAX_EXIT_PRIORITY).contains(&request.exit_priority) {
        return Err(UpdateHostError::Invalid(format!(
            "exit priority must be between 0 and {MAX_EXIT_PRIORITY}"
        )));
    }
    change(&state, &caller, id, Some(request.exit_priority)).await
}

/// Stops using a host as an EVPN exit node.
#[utoipa::path(
    delete,
    path = "/api/admin/hosts/{id}/exit-priority",
    tag = "admin",
    operation_id = "admin_clear_host_exit_priority",
    params(("id" = Uuid, Path, description = "The host to unmark")),
    responses(
        (status = 204, description = "The host is not marked as an exit node"),
        (status = 401, description = "Not signed in", body = crate::auth::ErrorView),
        (status = 403, description = "Only administrators may change exit priorities", body = crate::auth::ErrorView),
        (status = 404, description = "No host with this id", body = crate::auth::ErrorView),
    )
)]
pub(crate) async fn clear_exit_priority(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, UpdateHostError> {
    caller.require_admin()?;
    change(&state, &caller, id, None).await
}

/// One transaction: the change, its audit entry, and (only when something
/// changed) a reconcile request for every ready VPC.
async fn change(
    state: &AppState,
    caller: &Caller,
    id: Uuid,
    priority: Option<i16>,
) -> Result<StatusCode, UpdateHostError> {
    let mut tx = state.db().pool().begin().await?;
    let previous = hosts::set_exit_priority(&mut *tx, id, priority)
        .await?
        .ok_or(UpdateHostError::NotFound)?;
    let action = if priority.is_some() {
        "host.exit_priority.set"
    } else {
        "host.exit_priority.clear"
    };
    audit::record(
        &mut *tx,
        &NewAuditEntry {
            actor_kind: ActorKind::User,
            actor_id: Some(caller.id()),
            actor_name: caller.user.username.clone(),
            project_id: None,
            action: action.to_owned(),
            target_kind: Some("host".to_owned()),
            target_id: Some(id),
            operation_id: None,
            outcome: Outcome::Ok,
            source_ip: None,
            detail: Some(json!({"previous": previous, "exit_priority": priority})),
        },
    )
    .await?;
    if previous != priority {
        request_exit_sync(&mut tx, Some(caller.id())).await?;
    }
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Asks every ready VPC to reconcile, in the caller's transaction: its
/// generation goes up and an `update` operation queues the reconcile, as for
/// any spec change, so the provider compares the zone's exit nodes with the
/// host inventory (`actor`: the administrator, or `None` for the system).
/// Returns how many VPCs were asked. A VPC that is not ready or is being
/// deleted is left out: it settles on its own.
pub(crate) async fn request_exit_sync(
    conn: &mut PgConnection,
    actor: Option<Uuid>,
) -> Result<usize, sqlx::Error> {
    let vpcs: Vec<(Uuid, Uuid, String, i64)> = sqlx::query_as(
        "update resources set generation = generation + 1, \
         phase = case when phase = 'pending' then phase else 'updating' end \
         where kind = 'vpc' and deleting_at is null and status @> '{\"ready\": true}' \
         returning id, project_id, name, generation",
    )
    .fetch_all(&mut *conn)
    .await?;
    for (vpc, project, name, generation) in &vpcs {
        let operation: Uuid = sqlx::query_scalar(
            "insert into operations (project_id, resource_id, resource_kind, resource_name, \
             action, actor_id, target_generation) values ($1, $2, 'vpc', $3, 'update', $4, $5) \
             returning id",
        )
        .bind(project)
        .bind(vpc)
        .bind(name)
        .bind(actor)
        .bind(generation)
        .fetch_one(&mut *conn)
        .await?;
        nephos_engine::reconcile::request_reconcile(conn, *vpc, operation).await?;
    }
    Ok(vpcs.len())
}
