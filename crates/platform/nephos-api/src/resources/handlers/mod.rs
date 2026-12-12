//! Handlers of the generic resource routes and the operation read route.
//!
//! One set of handlers serves every kind in the `resource_kinds` table. The
//! per-kind part (the typed subtype row) goes through [`KindSpecStore`].
//! Every write runs in one transaction (supertype row, subtype row,
//! operation, reconcile job). The project lock precedes resource row locks
//! and serializes the write with project teardown. A `202` means a job exists.
//!
//! Known limits: the job's dedupe key is `reconcile:{resource}`, so while one
//! is queued a newer operation replaces its `operation_id`; the reconciler
//! adopts the newest one and finishes the ones it replaced with it.
//! `KindSpecStore::validate` runs before the transaction, so
//! two concurrent creates can both pass a quota check; stores re-check in
//! `insert` where it matters.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use nephos_core::resource::is_valid_name;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{FromRow, PgPool};
use time::OffsetDateTime;
use utoipa::ToSchema;
use uuid::Uuid;

use super::spec::{KindSpecStore, SpecError};
use crate::AppState;
use crate::auth::{Caller, Error, ErrorView, ProjectMember, project_member};

/// Path of `GET /api/kinds`.
pub const KINDS_PATH: &str = "/api/kinds";
/// Path of `GET|POST /api/projects/{id}/{kind}`.
pub const RESOURCES_PATH: &str = "/api/projects/{id}/{kind}";
/// Path of `GET|PATCH|DELETE /api/projects/{id}/{kind}/{resource_id}`.
pub const RESOURCE_PATH: &str = "/api/projects/{id}/{kind}/{resource_id}";
/// Path of `GET /api/operations/{id}`.
pub const OPERATION_PATH: &str = "/api/operations/{id}";

/// A resource route failure: an auth error, or a spec the kind refuses.
#[derive(Debug)]
pub enum ApiError {
    /// The common errors (sign-in, role, not found, ...).
    Common(Error),
    /// The server has no spec writer for the kind.
    NotWritable(String),
    /// The kind's validation said no.
    InvalidSpec(String, Option<String>),
    /// The name rule or the name is taken, with a user message.
    Name(StatusCode, &'static str),
}

impl From<Error> for ApiError {
    fn from(e: Error) -> Self {
        Self::Common(e)
    }
}

impl From<sqlx::Error> for ApiError {
    fn from(e: sqlx::Error) -> Self {
        Self::Common(e.into())
    }
}

impl From<SpecError> for ApiError {
    fn from(e: SpecError) -> Self {
        match e {
            SpecError::Invalid { reason, hint } => Self::InvalidSpec(reason, hint),
            SpecError::Conflict(m) => Self::Common(Error::Conflict(m)),
            SpecError::Forbidden => Self::Common(Error::Forbidden),
            SpecError::Database(e) => Self::Common(e.into()),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (status, error) = match self {
            Self::Common(e) => return e.into_response(),
            Self::NotWritable(kind) => (
                StatusCode::NOT_IMPLEMENTED,
                format!("this server cannot create or change {kind} resources yet"),
            ),
            Self::InvalidSpec(reason, hint) => (
                StatusCode::UNPROCESSABLE_ENTITY,
                match hint {
                    Some(hint) => format!("{reason}; {hint}"),
                    None => reason,
                },
            ),
            Self::Name(status, message) => (status, message.to_owned()),
        };
        (status, Json(ErrorView { error })).into_response()
    }
}

type ApiResult<T> = Result<T, ApiError>;

/// The `resources` columns a [`ResourceView`] reads, as a literal for `concat!`.
macro_rules! cols {
    () => {
        "id, project_id, kind, name, parent_id, phase::text as phase, \
     generation, observed_generation, error_reason, error_hint, created_by, created_at, \
     updated_at, deleting_at"
    };
}

mod operations;
mod read;
mod views;
mod write;

pub use operations::*;
pub use read::*;
pub use views::*;
pub use write::*;

/// A kind the routes serve: registered, enabled and not owned-only (those
/// are reached through their owner, ARC-08). Anything else is `404`.
async fn require_kind(pool: &PgPool, kind: &str) -> ApiResult<()> {
    let found: Option<(String,)> = sqlx::query_as(
        "select kind from resource_kinds where kind = $1 and enabled and not owned_only",
    )
    .bind(kind)
    .fetch_optional(pool)
    .await?;
    found.map(|_| ()).ok_or(Error::NotFound.into())
}

async fn load_resource(
    pool: &PgPool,
    project_id: Uuid,
    kind: &str,
    id: Uuid,
) -> ApiResult<ResourceView> {
    sqlx::query_as(concat!(
        "select ",
        cols!(),
        " from resources where id = $1 and project_id = $2 and kind = $3"
    ))
    .bind(id)
    .bind(project_id)
    .bind(kind)
    .fetch_optional(pool)
    .await?
    .ok_or(Error::NotFound.into())
}

/// Loads the resource and locks its row until the transaction ends.
async fn lock_resource(
    conn: &mut sqlx::PgConnection,
    project_id: Uuid,
    kind: &str,
    id: Uuid,
) -> ApiResult<ResourceView> {
    sqlx::query_as(concat!(
        "select ",
        cols!(),
        " from resources where id = $1 and project_id = $2 and kind = $3 for update"
    ))
    .bind(id)
    .bind(project_id)
    .bind(kind)
    .fetch_optional(conn)
    .await?
    .ok_or(Error::NotFound.into())
}

fn store_for<'a>(state: &'a AppState, kind: &str) -> ApiResult<&'a dyn KindSpecStore> {
    state
        .kind_specs()
        .get(kind)
        .map(|s| s.as_ref())
        .ok_or_else(|| ApiError::NotWritable(kind.to_owned()))
}

/// Maps the unique-name violation to `409` and a missing project to `404`.
pub(super) fn name_error(e: sqlx::Error) -> ApiError {
    let db = e.as_database_error();
    if db.is_some_and(|d| d.is_foreign_key_violation()) {
        return Error::NotFound.into();
    }
    if db.is_some_and(|d| d.is_unique_violation()) {
        ApiError::Name(
            StatusCode::CONFLICT,
            "a resource of this kind already has this name in the project",
        )
    } else {
        e.into()
    }
}

/// Inserts a queued operation for a change, copying kind and name (DB-08).
async fn insert_operation(
    conn: &mut sqlx::PgConnection,
    member: &ProjectMember,
    resource: &ResourceView,
    action: &str,
    generation: i64,
) -> ApiResult<Uuid> {
    let (id,): (Uuid,) = sqlx::query_as(
        "insert into operations (project_id, resource_id, resource_kind, resource_name, action, \
         actor_id, target_generation) values ($1, $2, $3, $4, $5, $6, $7) returning id",
    )
    .bind(member.project_id)
    .bind(resource.id)
    .bind(&resource.kind)
    .bind(&resource.name)
    .bind(action)
    .bind(member.caller.id())
    .bind(generation)
    .fetch_one(conn)
    .await?;
    Ok(id)
}

/// Queues the reconcile job in the caller's transaction, so it commits with
/// the operation. A job already queued for the resource keeps its place but
/// takes the newest operation id and is due now; the engine owns the rules
/// ([`nephos_engine::reconcile::request_reconcile`]) and is woken on commit.
pub(super) async fn enqueue_reconcile(
    conn: &mut sqlx::PgConnection,
    resource_id: Uuid,
    operation_id: Uuid,
) -> ApiResult<()> {
    nephos_engine::reconcile::request_reconcile(conn, resource_id, operation_id).await?;
    Ok(())
}
