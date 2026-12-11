//! Admin-only adoption admission and decision routes.

mod admission;
mod decision;
#[cfg(test)]
mod tests;

use std::collections::BTreeMap;

use axum::body::Bytes;
use axum::extract::{
    Path, Request, State,
    rejection::{BytesRejection, JsonRejection, PathRejection},
};
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router, middleware};
use nephos_engine::reconcile::request_reconcile;
use serde::{Deserialize, Serialize};
use sqlx::PgConnection;
use utoipa::ToSchema;
use uuid::Uuid;

use self::decision::{Decision, decide};
use crate::AppState;
use crate::auth::{Caller, Error, ErrorView};

const ADOPTIONS: &str = "/api/admin/adoptions";
const CANDIDATES: &str = "/api/admin/adoptions/candidates";
const CONFIRM: &str = "/api/admin/adoptions/{id}/confirm";
const ROLLBACK: &str = "/api/admin/adoptions/{id}/rollback";
const PREPARE_ACTION: &str = "adoption_prepare";

pub(crate) fn router(state: AppState) -> Router<AppState> {
    Router::new()
        .route(CANDIDATES, get(list_candidates))
        .route(ADOPTIONS, post(start))
        .route(CONFIRM, post(confirm))
        .route(ROLLBACK, post(rollback))
        .route_layer(middleware::from_fn_with_state(state.clone(), authorize))
        .layer(middleware::from_fn_with_state(
            state,
            crate::auth::resolve_caller,
        ))
}

/// An untagged QEMU member of the Nephos Proxmox pool.
#[derive(Serialize, ToSchema)]
pub struct CandidateView {
    pub vmid: u32,
    pub node: String,
    pub name: Option<String>,
    pub status: String,
    pub cores: Option<u32>,
    pub memory_mib: Option<u64>,
    pub disks: BTreeMap<String, String>,
    pub nics: BTreeMap<String, String>,
}

impl From<pve_client::AdoptionCandidate> for CandidateView {
    fn from(candidate: pve_client::AdoptionCandidate) -> Self {
        let pve_client::AdoptionCandidate {
            vmid,
            node,
            name,
            status,
            cores,
            memory_mib,
            disks,
            nics,
            ..
        } = candidate;
        Self {
            vmid,
            node,
            name,
            status,
            cores,
            memory_mib,
            disks,
            nics,
        }
    }
}

/// The source and the destination of a full-clone adoption.
#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct StartAdoption {
    pub project_id: Uuid,
    pub subnet_id: Uuid,
    pub source_vmid: u32,
    pub name: String,
}

/// The accepted adoption and operation to watch.
#[derive(Serialize, ToSchema)]
pub struct AdoptionAccepted {
    pub adoption_id: Uuid,
    pub operation_id: Uuid,
}

#[derive(Debug, thiserror::Error)]
pub enum AdoptionError {
    #[error(transparent)]
    Auth(#[from] Error),
    #[error(transparent)]
    Sql(#[from] sqlx::Error),
    #[error("{0}")]
    Missing(&'static str),
    #[error("the Proxmox connection is unavailable")]
    Unavailable,
    #[error("private address allocation is contended")]
    AddressContended,
}

impl IntoResponse for AdoptionError {
    fn into_response(self) -> Response {
        let status = match self {
            Self::Auth(error) => return error.into_response(),
            Self::Sql(error) => return Error::from(error).into_response(),
            Self::Missing(_) => StatusCode::NOT_FOUND,
            Self::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
            Self::AddressContended => StatusCode::SERVICE_UNAVAILABLE,
        };
        (
            status,
            Json(ErrorView {
                error: self.to_string(),
            }),
        )
            .into_response()
    }
}

pub(crate) fn provider_unavailable(_: nephos_prov_vm::Error) -> AdoptionError {
    // Provider errors may include connection or source configuration details.
    tracing::warn!("adoption provider unavailable");
    AdoptionError::Unavailable
}

type DecisionBody = Result<Bytes, BytesRejection>;
type Accepted = (StatusCode, Json<AdoptionAccepted>);

fn accepted(adoption_id: Uuid, operation_id: Uuid) -> Accepted {
    (
        StatusCode::ACCEPTED,
        Json(AdoptionAccepted {
            adoption_id,
            operation_id,
        }),
    )
}

async fn authorize(
    State(state): State<AppState>,
    caller: Caller,
    request: Request,
    next: middleware::Next,
) -> Result<Response, Error> {
    caller.require_admin()?;
    if caller.session_token_hash().is_none()
        || (request.method() == Method::POST
            && !crate::console::origin_allowed(request.headers(), state.public_url()))
    {
        return Err(Error::Forbidden);
    }
    Ok(next.run(request).await)
}

#[utoipa::path(get, path = "/api/admin/adoptions/candidates", tag = "adoptions", responses(
    (status = 200, description = "Pool candidates", body = [CandidateView]),
    (status = 401, description = "Sign-in required", body = ErrorView),
    (status = 403, description = "Administrator session required", body = ErrorView),
    (status = 503, description = "Proxmox unavailable", body = ErrorView),
))]
pub async fn list_candidates(
    State(state): State<AppState>,
) -> Result<Json<Vec<CandidateView>>, AdoptionError> {
    let candidates = state
        .adoption_reader()
        .await?
        .candidates()
        .await
        .map_err(provider_unavailable)?;
    Ok(Json(
        candidates.into_iter().map(CandidateView::from).collect(),
    ))
}

#[utoipa::path(post, path = "/api/admin/adoptions", tag = "adoptions", request_body = StartAdoption, responses(
    (status = 202, description = "Preparation queued", body = AdoptionAccepted),
    (status = 400, description = "Invalid request", body = ErrorView),
    (status = 401, description = "Sign-in required", body = ErrorView),
    (status = 403, description = "Administrator session required", body = ErrorView),
    (status = 404, description = "Source, project or subnet missing", body = ErrorView),
    (status = 409, description = "Source, destination or capacity conflict", body = ErrorView),
    (status = 503, description = "Proxmox unavailable", body = ErrorView),
))]
pub async fn start(
    State(state): State<AppState>,
    caller: Caller,
    body: Result<Json<StartAdoption>, JsonRejection>,
) -> Result<Accepted, AdoptionError> {
    let Json(body) = body.map_err(|_| Error::BadRequest("invalid adoption request"))?;
    if !nephos_core::resource::is_valid_name(&body.name)
        || !(100..=999_999_999).contains(&body.source_vmid)
    {
        return Err(Error::BadRequest("invalid name or source VMID").into());
    }
    let reader = state.adoption_reader().await?;
    ensure_available(&state, reader.as_ref()).await?;
    let source = reader
        .candidate(body.source_vmid)
        .await
        .map_err(provider_unavailable)?
        .ok_or(AdoptionError::Missing(
            "adoption source not found in the pool",
        ))?;
    for _ in 0..512 {
        let mut tx = state.db().pool().begin().await?;
        let (adoption, vm) =
            match admission::reserve(&mut tx, &body, &source, reader.vmid_min(), caller.id()).await
            {
                Err(AdoptionError::AddressContended) => {
                    tx.rollback().await?;
                    continue;
                }
                result => result?,
            };
        let operation = Uuid::now_v7();
        enqueue(&mut tx, vm, operation, PREPARE_ACTION, caller.id()).await?;
        tx.commit().await?;
        return Ok(accepted(adoption, operation));
    }
    Err(AdoptionError::AddressContended)
}

async fn ensure_available(
    state: &AppState,
    reader: &dyn nephos_prov_vm::AdoptionReader,
) -> Result<(), AdoptionError> {
    if state.cluster_read_only() {
        return Err(AdoptionError::Unavailable);
    }
    reader
        .check_adoption_ready()
        .await
        .map_err(provider_unavailable)
}

#[utoipa::path(post, path = "/api/admin/adoptions/{id}/confirm", tag = "adoptions",
    params(("id" = Uuid, Path, description = "Adoption ID")), responses(
    (status = 202, description = "Confirmation accepted", body = AdoptionAccepted),
    (status = 400, description = "Invalid request", body = ErrorView),
    (status = 401, description = "Sign-in required", body = ErrorView),
    (status = 403, description = "Administrator session required", body = ErrorView),
    (status = 404, description = "Adoption missing", body = ErrorView),
    (status = 409, description = "Adoption state or decision conflict", body = ErrorView),
    (status = 503, description = "Proxmox unavailable", body = ErrorView),
))]
pub async fn confirm(
    State(state): State<AppState>,
    caller: Caller,
    path: Result<Path<Uuid>, PathRejection>,
    body: DecisionBody,
) -> Result<Accepted, AdoptionError> {
    decide(state, caller, path, body, Decision::Confirm).await
}

#[utoipa::path(post, path = "/api/admin/adoptions/{id}/rollback", tag = "adoptions",
    params(("id" = Uuid, Path, description = "Adoption ID")), responses(
    (status = 202, description = "Rollback accepted", body = AdoptionAccepted),
    (status = 400, description = "Invalid request", body = ErrorView),
    (status = 401, description = "Sign-in required", body = ErrorView),
    (status = 403, description = "Administrator session required", body = ErrorView),
    (status = 404, description = "Adoption missing", body = ErrorView),
    (status = 409, description = "Adoption state or decision conflict", body = ErrorView),
    (status = 503, description = "Proxmox unavailable", body = ErrorView),
))]
pub async fn rollback(
    State(state): State<AppState>,
    caller: Caller,
    path: Result<Path<Uuid>, PathRejection>,
    body: DecisionBody,
) -> Result<Accepted, AdoptionError> {
    decide(state, caller, path, body, Decision::Rollback).await
}

async fn enqueue(
    conn: &mut PgConnection,
    vm: Uuid,
    operation: Uuid,
    action: &str,
    actor: Uuid,
) -> Result<(), AdoptionError> {
    sqlx::query_scalar::<_, Uuid>(
        "insert into operations (id, project_id, resource_id, resource_kind, resource_name,
                                 action, actor_id, target_generation)
         select $2, project_id, id, kind, name, $3, $4, generation from resources
         where id = $1 returning id",
    )
    .bind(vm)
    .bind(operation)
    .bind(action)
    .bind(actor)
    .fetch_one(&mut *conn)
    .await?;
    request_reconcile(conn, vm, operation).await?;
    Ok(())
}
