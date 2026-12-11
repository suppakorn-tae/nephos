//! `GET|PUT /api/auth/providers/{id}/group-mappings` — administrator
//! administration of an OIDC provider's group-to-project role mappings
//! (ACC-03).
//!
//! Both routes resolve the caller ([`crate::auth::resolve_caller`]) and require
//! an administrator ([`crate::auth::Caller::require_admin`]). Mapping edits
//! apply to grants at the next successful login through the provider; this
//! endpoint only configures the mapping set.

use std::collections::{BTreeMap, BTreeSet};

use axum::Json;
use axum::Router;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::AppState;
use crate::auth::Caller;
use crate::auth::ErrorView;
use nephos_store::oidc_group_mappings as store;

/// `GET|PUT /api/auth/providers/{id}/group-mappings`.
pub const GROUP_MAPPINGS_PATH: &str = "/api/auth/providers/{id}/group-mappings";

/// Hard cap on the number of mappings in one replacement request.
const MAX_MAPPINGS: usize = 1024;
/// Hard cap on the PUT request body size.
const MAX_BODY_BYTES: usize = 1024 * 1024;
/// Group name limits: 1-256 UTF-8 bytes, no control characters, not
/// whitespace-only.
const GROUP_NAME_MAX_BYTES: usize = 256;

/// One group-to-project role mapping, in a request or a response.
#[derive(Clone, Debug, Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct GroupMapping {
    /// Exact, case-sensitive group name from the OIDC token.
    pub group_name: String,
    /// Project the mapping grants a role in.
    pub project_id: Uuid,
    /// Project role: `owner`, `member` or `viewer`.
    pub role: String,
}

/// A provider's full group mapping set.
#[derive(Clone, Debug, Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct GroupMappingsView {
    /// The provider's mappings for live projects, sorted by group name then
    /// project UUID.
    pub mappings: Vec<GroupMapping>,
}

impl From<Vec<store::Mapping>> for GroupMappingsView {
    fn from(mappings: Vec<store::Mapping>) -> Self {
        Self {
            mappings: mappings
                .into_iter()
                .map(|m| GroupMapping {
                    group_name: m.group_name,
                    project_id: m.project_id,
                    role: m.role,
                })
                .collect(),
        }
    }
}

/// Errors answered by the group-mappings routes, with precise status codes.
#[derive(Debug)]
pub(crate) enum RouteError {
    /// 401 — the request is not authenticated.
    Unauthorized,
    /// 403 — the caller is not an administrator.
    Forbidden,
    /// 400 — the request cannot be used.
    BadRequest(&'static str),
    /// 404 — the provider or a referenced project does not exist.
    NotFound,
    /// 415 — the request content type is not `application/json`.
    UnsupportedMediaType,
    /// 413 — the request body is too large.
    PayloadTooLarge,
    /// 500 — a database or audit failure.
    Internal,
}

impl From<crate::auth::Error> for RouteError {
    fn from(error: crate::auth::Error) -> Self {
        match error {
            crate::auth::Error::Unauthorized => RouteError::Unauthorized,
            crate::auth::Error::Forbidden => RouteError::Forbidden,
            other => {
                tracing::warn!(%other, "unexpected auth error in group-mappings route");
                RouteError::Internal
            }
        }
    }
}

impl From<store::Error> for RouteError {
    fn from(error: store::Error) -> Self {
        match error {
            store::Error::ProviderNotFound(_) | store::Error::ProjectNotFound(_) => {
                RouteError::NotFound
            }
            store::Error::DuplicateMapping(_) => RouteError::BadRequest("duplicate group mapping"),
            store::Error::Sql(_) | store::Error::Audit(_) => RouteError::Internal,
        }
    }
}

impl IntoResponse for RouteError {
    fn into_response(self) -> Response {
        let (status, message) = match self {
            RouteError::Unauthorized => (StatusCode::UNAUTHORIZED, "sign in to use this API"),
            RouteError::Forbidden => (StatusCode::FORBIDDEN, "only an administrator can do this"),
            RouteError::BadRequest(message) => (StatusCode::BAD_REQUEST, message),
            RouteError::NotFound => (StatusCode::NOT_FOUND, "no provider or project has this id"),
            RouteError::UnsupportedMediaType => (
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "expected application/json content type",
            ),
            RouteError::PayloadTooLarge => {
                (StatusCode::PAYLOAD_TOO_LARGE, "request body is too large")
            }
            RouteError::Internal => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "an internal error stopped the request; the server log has the detail",
            ),
        };
        (
            status,
            Json(ErrorView {
                error: message.to_owned(),
            }),
        )
            .into_response()
    }
}

/// `GET /api/auth/providers/{id}/group-mappings` — the provider's mappings.
#[utoipa::path(
    get,
    path = GROUP_MAPPINGS_PATH,
    tag = "auth",
    params(("id" = Uuid, Path, description = "The provider's id")),
    responses(
        (status = 200, description = "The provider's group mappings", body = GroupMappingsView),
        (status = 401, description = "Not signed in", body = ErrorView),
        (status = 403, description = "Not an administrator", body = ErrorView),
        (status = 404, description = "No provider has this id", body = ErrorView)
    )
)]
pub(crate) async fn list_group_mappings(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<String>,
) -> Result<Json<GroupMappingsView>, RouteError> {
    caller.require_admin().map_err(RouteError::from)?;
    let provider_id =
        Uuid::parse_str(&id).map_err(|_| RouteError::BadRequest("malformed provider id"))?;
    let mappings = store::list_mappings(state.db().pool(), provider_id)
        .await
        .map_err(RouteError::from)?;
    Ok(Json(GroupMappingsView::from(mappings)))
}

/// `PUT /api/auth/providers/{id}/group-mappings` — atomically replace the
/// provider's mapping set.
#[utoipa::path(
    put,
    path = GROUP_MAPPINGS_PATH,
    tag = "auth",
    params(("id" = Uuid, Path, description = "The provider's id")),
    request_body = GroupMappingsView,
    responses(
        (status = 200, description = "The mapping set was replaced", body = GroupMappingsView),
        (status = 400, description = "The request cannot be used", body = ErrorView),
        (status = 401, description = "Not signed in", body = ErrorView),
        (status = 403, description = "Not an administrator", body = ErrorView),
        (status = 404, description = "No provider or project has this id", body = ErrorView),
        (status = 413, description = "The request body is too large", body = ErrorView),
        (status = 415, description = "Unsupported content type", body = ErrorView),
        (status = 500, description = "A database or audit failure", body = ErrorView)
    )
)]
pub(crate) async fn replace_group_mappings(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<String>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Json<GroupMappingsView>, RouteError> {
    caller.require_admin().map_err(RouteError::from)?;
    let provider_id =
        Uuid::parse_str(&id).map_err(|_| RouteError::BadRequest("malformed provider id"))?;
    let pool = state.db().pool();

    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    if !content_type.starts_with("application/json") {
        return Err(RouteError::UnsupportedMediaType);
    }

    if bytes.len() > MAX_BODY_BYTES {
        return Err(RouteError::PayloadTooLarge);
    }

    let view: GroupMappingsView = serde_json::from_slice(&bytes)
        .map_err(|_| RouteError::BadRequest("malformed request body"))?;

    if view.mappings.len() > MAX_MAPPINGS {
        return Err(RouteError::BadRequest("too many group mappings"));
    }

    let mut mappings = Vec::with_capacity(view.mappings.len());
    let mut seen: BTreeSet<(String, Uuid)> = BTreeSet::new();
    let mut owner_projects: BTreeSet<Uuid> = BTreeSet::new();
    for mapping in &view.mappings {
        match mapping.role.as_str() {
            "owner" => {
                owner_projects.insert(mapping.project_id);
            }
            "member" | "viewer" => {}
            _ => return Err(RouteError::BadRequest("invalid role")),
        }
        let name_bytes = mapping.group_name.as_bytes();
        if name_bytes.is_empty() || name_bytes.len() > GROUP_NAME_MAX_BYTES {
            return Err(RouteError::BadRequest(
                "group name must be 1-256 UTF-8 bytes",
            ));
        }
        if mapping.group_name.trim().is_empty() {
            return Err(RouteError::BadRequest(
                "group name must not be whitespace-only",
            ));
        }
        if mapping
            .group_name
            .bytes()
            .any(|byte| byte < 0x20 || byte == 0x7f)
        {
            return Err(RouteError::BadRequest(
                "group name must not contain control characters",
            ));
        }
        if !seen.insert((mapping.group_name.clone(), mapping.project_id)) {
            return Err(RouteError::BadRequest("duplicate group mapping"));
        }
        mappings.push(store::Mapping {
            group_name: mapping.group_name.clone(),
            project_id: mapping.project_id,
            role: mapping.role.clone(),
        });
    }

    // Every referenced project must exist and not be deleting (404 before any
    // owner-check, so a missing project is not confused with an ownerless one).
    if !mappings.is_empty() {
        let project_ids: Vec<Uuid> = mappings.iter().map(|m| m.project_id).collect();
        let live: Vec<Uuid> = sqlx::query_scalar(
            "select id from projects where id = any($1) and deleting_at is null",
        )
        .bind(&project_ids)
        .fetch_all(pool)
        .await
        .map_err(|_| RouteError::Internal)?;
        let live: BTreeSet<Uuid> = live.into_iter().collect();
        for id in &project_ids {
            if !live.contains(id) {
                return Err(RouteError::NotFound);
            }
        }
    }

    // A project mapped to `owner` must keep at least one manual owner
    // (project_members row with role `owner`; ACC-01).
    if !owner_projects.is_empty() {
        let owner_project_ids: Vec<Uuid> = owner_projects.into_iter().collect();
        let owner_counts: Vec<(Uuid, i64)> = sqlx::query_as(
            "select project_id, count(*) \
             from project_members \
             where project_id = any($1) and role = 'owner'::project_role \
             group by project_id",
        )
        .bind(&owner_project_ids)
        .fetch_all(pool)
        .await
        .map_err(|_| RouteError::Internal)?;
        let owner_counts: BTreeMap<Uuid, i64> = owner_counts.into_iter().collect();
        for project_id in &owner_project_ids {
            if owner_counts.get(project_id).copied().unwrap_or(0) == 0 {
                return Err(RouteError::BadRequest(
                    "the project must keep at least one manual owner",
                ));
            }
        }
    }

    let actor = store::Actor {
        user_id: caller.id(),
        username: &caller.user.username,
        source_ip: None,
    };
    let saved = store::replace_mappings(pool, &actor, provider_id, &mappings)
        .await
        .map_err(RouteError::from)?;
    Ok(Json(GroupMappingsView::from(saved)))
}

/// Builds the group-mappings sub-router.
///
/// `resolve_caller` runs outermost so every route sees the signed-in caller
/// (or answers `401`); handlers then require an administrator.
pub fn router(state: AppState) -> Router<AppState> {
    Router::new()
        .route(
            GROUP_MAPPINGS_PATH,
            get(list_group_mappings).put(replace_group_mappings),
        )
        .layer(middleware::from_fn_with_state(
            state.clone(),
            crate::auth::resolve_caller,
        ))
        .with_state(state)
}

#[cfg(test)]
#[path = "oidc_group_mappings_auth_tests.rs"]
mod oidc_group_mappings_auth_tests;
#[cfg(test)]
#[path = "oidc_group_mappings_error_tests.rs"]
mod oidc_group_mappings_error_tests;
#[cfg(test)]
#[path = "oidc_group_mappings_get_tests.rs"]
mod oidc_group_mappings_get_tests;
#[cfg(test)]
#[path = "oidc_group_mappings_put_tests.rs"]
mod oidc_group_mappings_put_tests;
#[cfg(test)]
#[path = "oidc_group_mappings_tests.rs"]
mod oidc_group_mappings_tests;
#[cfg(test)]
#[path = "oidc_group_mappings_validation_tests.rs"]
mod oidc_group_mappings_validation_tests;
