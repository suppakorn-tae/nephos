//! Handlers of the generic resource routes and the operation read route.
//!
//! One set of handlers serves every kind in the `resource_kinds` table. The
//! per-kind part (the typed subtype row) goes through [`KindSpecStore`].
//! Every write runs in one transaction (supertype row, subtype row,
//! operation, reconcile job) and locks the resource row first, so a `202`
//! always means a job exists and concurrent writes cannot interleave.
//!
//! Known limits: the job's dedupe key is `reconcile:{resource}`, so while one
//! is queued a newer operation replaces its `operation_id` (the reconciler
//! adopting `jobs.operation_id` is issue #164; until then the API operation
//! stays `queued`). `KindSpecStore::validate` runs before the transaction, so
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

/// A registered resource kind, for the dashboard's service list (ARC-11).
#[derive(Debug, Serialize, FromRow, ToSchema)]
pub struct KindView {
    /// The kind, e.g. `vm`; also the path segment of its routes.
    pub kind: String,
    /// The service it belongs to: `Compute`, `Networking`, `Storage`.
    pub service: String,
    /// The name shown in the dashboard, e.g. `Virtual Machines`.
    pub display_name: String,
    /// Whether users can create it through the API; `false` when the server
    /// has no spec writer for the kind yet.
    #[sqlx(skip)]
    pub writable: bool,
}

/// One resource as a list row.
#[derive(Debug, Serialize, FromRow, ToSchema)]
pub struct ResourceView {
    /// Permanent id (UUIDv7).
    pub id: Uuid,
    /// The project that owns it.
    pub project_id: Uuid,
    /// The kind, e.g. `vm`.
    pub kind: String,
    /// Name, unique per project and kind. Renaming never touches Proxmox.
    pub name: String,
    /// The owning resource, if any.
    pub parent_id: Option<Uuid>,
    /// Lifecycle phase: `pending`, `provisioning`, `ready`, `updating`, `error`, `deleting`.
    pub phase: String,
    /// Bumped on every spec change.
    pub generation: i64,
    /// The generation the reconciler has applied.
    pub observed_generation: i64,
    /// What failed, in user words.
    pub error_reason: Option<String>,
    /// What to do next.
    pub error_hint: Option<String>,
    /// Who created it.
    pub created_by: Option<Uuid>,
    /// Creation time, UTC.
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    /// Last change, UTC.
    #[serde(with = "time::serde::rfc3339")]
    pub updated_at: OffsetDateTime,
    /// When deletion was requested.
    #[serde(with = "time::serde::rfc3339::option")]
    pub deleting_at: Option<OffsetDateTime>,
}

/// One observed condition of a resource.
#[derive(Debug, Serialize, FromRow, ToSchema)]
pub struct ConditionView {
    /// The condition type, e.g. `Ready`.
    #[sqlx(rename = "type")]
    #[serde(rename = "type")]
    pub kind: String,
    /// `true`, `false` or `unknown`.
    pub status: String,
    /// A short machine-friendly reason.
    pub reason: Option<String>,
    /// A sentence for people.
    pub message: Option<String>,
    /// The generation it was observed at.
    pub observed_generation: i64,
    /// When the status last changed, UTC.
    #[serde(with = "time::serde::rfc3339")]
    pub last_transition_at: OffsetDateTime,
}

/// One resource with its spec and conditions.
#[derive(Debug, Serialize, ToSchema)]
pub struct ResourceDetail {
    /// The resource's own fields.
    #[serde(flatten)]
    pub resource: ResourceView,
    /// What the user asked for; the shape depends on the kind.
    pub spec: Option<Value>,
    /// What the reconciler observed.
    pub conditions: Vec<ConditionView>,
}

/// Body of `POST` and `PATCH` on a resource.
#[derive(Debug, Deserialize, ToSchema)]
pub struct WriteResourceRequest {
    /// The name. On create an empty or missing name is generated; on update
    /// it renames the resource without touching Proxmox (PRJ-05).
    #[serde(default)]
    pub name: Option<String>,
    /// The kind-specific spec. Required on create; on update a change bumps
    /// the generation and starts an operation.
    #[serde(default)]
    pub spec: Option<Value>,
    /// The owning resource, on create.
    #[serde(default)]
    pub parent_id: Option<Uuid>,
}

/// The answer to a write: the operation to watch (VM-03).
#[derive(Debug, Serialize, ToSchema)]
pub struct Accepted {
    /// The resource the write changed.
    pub resource_id: Uuid,
    /// The operation applying the change; `null` for a rename, which has
    /// nothing to apply.
    pub operation_id: Option<Uuid>,
}

/// One step of an operation (UX-02).
#[derive(Debug, Serialize, FromRow, ToSchema)]
pub struct StepView {
    /// Position in the operation, from 0.
    pub seq: i16,
    /// Step name, e.g. `clone`.
    pub name: String,
    /// When it started, UTC.
    #[serde(with = "time::serde::rfc3339")]
    pub started_at: OffsetDateTime,
    /// When it finished, UTC; `null` while it runs.
    #[serde(with = "time::serde::rfc3339::option")]
    pub finished_at: Option<OffsetDateTime>,
    /// `ok`, `failed` or `skipped`; `null` while it runs.
    pub outcome: Option<String>,
}

/// An operation with its steps.
#[derive(Debug, Serialize, ToSchema)]
pub struct OperationView {
    /// The operation id.
    pub id: Uuid,
    /// The project, `null` for an admin action.
    pub project_id: Option<Uuid>,
    /// The resource, `null` once it is gone.
    pub resource_id: Option<Uuid>,
    /// The resource's kind at the time.
    pub resource_kind: String,
    /// The resource's name at the time.
    pub resource_name: String,
    /// `create`, `update`, `delete`, ...
    pub action: String,
    /// `queued`, `running`, `waiting`, `succeeded`, `failed` or `cancelled`.
    pub status: String,
    /// The generation the operation applies.
    pub target_generation: Option<i64>,
    /// What failed, in user words.
    pub error_message: Option<String>,
    /// What to do next.
    pub error_hint: Option<String>,
    /// Queued at, UTC.
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    /// Finished at, UTC.
    #[serde(with = "time::serde::rfc3339::option")]
    pub finished_at: Option<OffsetDateTime>,
    /// The steps recorded so far, in order.
    pub steps: Vec<StepView>,
}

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
fn name_error(e: sqlx::Error) -> ApiError {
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
/// takes the newest operation id; the engine is woken on commit.
async fn enqueue_reconcile(
    conn: &mut sqlx::PgConnection,
    resource_id: Uuid,
    operation_id: Uuid,
) -> ApiResult<()> {
    sqlx::query(
        "insert into jobs (job_type, dedupe_key, resource_id, operation_id) \
         values ('reconcile', $1, $2, $3) \
         on conflict (dedupe_key) do update set operation_id = excluded.operation_id",
    )
    .bind(format!("reconcile:{resource_id}"))
    .bind(resource_id)
    .bind(operation_id)
    .execute(&mut *conn)
    .await?;
    sqlx::query("select pg_notify($1, '')")
        .bind(nephos_engine::queue::DEFAULT_CHANNEL)
        .execute(conn)
        .await?;
    Ok(())
}

/// `GET /api/kinds` the registered kinds, for the dashboard's service list (ARC-11).
#[utoipa::path(
    get,
    path = "/api/kinds",
    tag = "resources",
    responses(
        (status = 200, description = "The kinds users can list and create", body = Vec<KindView>),
        (status = 401, description = "Not signed in", body = ErrorView),
    )
)]
pub async fn list_kinds(
    State(state): State<AppState>,
    _caller: Caller,
) -> ApiResult<Json<Vec<KindView>>> {
    let mut kinds: Vec<KindView> = sqlx::query_as(
        "select kind, service, display_name from resource_kinds \
         where enabled and not owned_only order by service, display_name",
    )
    .fetch_all(state.db().pool())
    .await?;
    for k in &mut kinds {
        k.writable = state.kind_specs().get(&k.kind).is_some();
    }
    Ok(Json(kinds))
}

/// `GET /api/projects/{id}/{kind}` the project's resources of one kind.
#[utoipa::path(
    get,
    path = "/api/projects/{id}/{kind}",
    tag = "resources",
    params(
        ("id" = Uuid, Path, description = "The project's id"),
        ("kind" = String, Path, description = "The resource kind, e.g. vm"),
    ),
    responses(
        (status = 200, description = "The resources", body = Vec<ResourceView>),
        (status = 401, description = "Not signed in", body = ErrorView),
        (status = 404, description = "Not a member, or unknown kind", body = ErrorView),
    )
)]
pub async fn list_resources(
    State(state): State<AppState>,
    caller: Caller,
    Path((project, kind)): Path<(Uuid, String)>,
) -> ApiResult<Json<Vec<ResourceView>>> {
    let pool = state.db().pool();
    project_member(pool, &caller, project).await?;
    require_kind(pool, &kind).await?;
    let rows = sqlx::query_as(concat!(
        "select ",
        cols!(),
        " from resources where project_id = $1 and kind = $2 \
         order by created_at, id"
    ))
    .bind(project)
    .bind(&kind)
    .fetch_all(pool)
    .await?;
    Ok(Json(rows))
}

/// `POST /api/projects/{id}/{kind}` create a resource; answers `202` with the operation.
#[utoipa::path(
    post,
    path = "/api/projects/{id}/{kind}",
    tag = "resources",
    params(
        ("id" = Uuid, Path, description = "The project's id"),
        ("kind" = String, Path, description = "The resource kind, e.g. vm"),
    ),
    request_body = WriteResourceRequest,
    responses(
        (status = 202, description = "Accepted; watch the operation", body = Accepted),
        (status = 400, description = "The request cannot be used", body = ErrorView),
        (status = 403, description = "Viewers cannot create", body = ErrorView),
        (status = 404, description = "Not a member, or unknown kind", body = ErrorView),
        (status = 409, description = "The name is taken", body = ErrorView),
        (status = 422, description = "The spec is refused", body = ErrorView),
        (status = 501, description = "The server cannot create this kind yet", body = ErrorView),
    )
)]
pub async fn create_resource(
    State(state): State<AppState>,
    caller: Caller,
    Path((project, kind)): Path<(Uuid, String)>,
    Json(body): Json<WriteResourceRequest>,
) -> ApiResult<(StatusCode, Json<Accepted>)> {
    let pool = state.db().pool();
    let member = project_member(pool, &caller, project).await?;
    member.require_write()?;
    require_kind(pool, &kind).await?;
    let store = store_for(&state, &kind)?;
    let spec = body
        .spec
        .ok_or(Error::BadRequest("a spec is required to create a resource"))?;
    let id = Uuid::now_v7();
    let name = match body.name.filter(|n| !n.is_empty()) {
        Some(name) => name,
        None => format!("{kind}-{}", &id.simple().to_string()[20..]),
    };
    if !is_valid_name(&name) {
        return Err(ApiError::Name(
            StatusCode::BAD_REQUEST,
            "a name is 1-63 characters: lower-case letters, digits and dashes, not starting or ending with a dash",
        ));
    }
    store.validate(pool, project, &spec, None).await?;

    let mut tx = pool.begin().await?;
    if let Some(parent) = body.parent_id {
        // The owner must be live and in this project: children are deleted
        // with their parent (ARC-08), so a foreign parent would cross projects.
        let ok: Option<(Uuid,)> = sqlx::query_as(
            "select id from resources where id = $1 and project_id = $2 \
             and deleting_at is null for share",
        )
        .bind(parent)
        .bind(project)
        .fetch_optional(&mut *tx)
        .await?;
        if ok.is_none() {
            return Err(ApiError::Name(
                StatusCode::UNPROCESSABLE_ENTITY,
                "the parent does not exist in this project or is being deleted",
            ));
        }
    }
    let resource: ResourceView = sqlx::query_as(concat!(
        "insert into resources (id, project_id, kind, name, parent_id, created_by) \
         values ($1, $2, $3, $4, $5, $6) returning ",
        cols!(),
        ""
    ))
    .bind(id)
    .bind(project)
    .bind(&kind)
    .bind(&name)
    .bind(body.parent_id)
    .bind(caller.id())
    .fetch_one(&mut *tx)
    .await
    .map_err(name_error)?;
    store.insert(&mut tx, id, &spec).await?;
    let operation_id = insert_operation(&mut tx, &member, &resource, "create", 1).await?;
    enqueue_reconcile(&mut tx, id, operation_id).await?;
    tx.commit().await?;
    Ok((
        StatusCode::ACCEPTED,
        Json(Accepted {
            resource_id: id,
            operation_id: Some(operation_id),
        }),
    ))
}

/// `GET /api/projects/{id}/{kind}/{resource_id}` one resource with spec and conditions.
#[utoipa::path(
    get,
    path = "/api/projects/{id}/{kind}/{resource_id}",
    tag = "resources",
    params(
        ("id" = Uuid, Path, description = "The project's id"),
        ("kind" = String, Path, description = "The resource kind, e.g. vm"),
        ("resource_id" = Uuid, Path, description = "The resource's id"),
    ),
    responses(
        (status = 200, description = "The resource", body = ResourceDetail),
        (status = 401, description = "Not signed in", body = ErrorView),
        (status = 404, description = "Not a member, unknown kind or resource", body = ErrorView),
    )
)]
pub async fn get_resource(
    State(state): State<AppState>,
    caller: Caller,
    Path((project, kind, id)): Path<(Uuid, String, Uuid)>,
) -> ApiResult<Json<ResourceDetail>> {
    let pool = state.db().pool();
    project_member(pool, &caller, project).await?;
    require_kind(pool, &kind).await?;
    let resource = load_resource(pool, project, &kind, id).await?;
    let spec = match state.kind_specs().get(&kind) {
        Some(store) => store.read(pool, id).await?,
        None => None,
    };
    let conditions = sqlx::query_as(
        "select type, status::text as status, reason, message, observed_generation, \
         last_transition_at from resource_conditions where resource_id = $1 order by type",
    )
    .bind(id)
    .fetch_all(pool)
    .await?;
    Ok(Json(ResourceDetail {
        resource,
        spec,
        conditions,
    }))
}

/// `PATCH /api/projects/{id}/{kind}/{resource_id}` rename and/or change the spec.
///
/// A rename answers `200` and never touches Proxmox (PRJ-05). A spec change
/// bumps the generation, creates an operation and answers `202`.
#[utoipa::path(
    patch,
    path = "/api/projects/{id}/{kind}/{resource_id}",
    tag = "resources",
    params(
        ("id" = Uuid, Path, description = "The project's id"),
        ("kind" = String, Path, description = "The resource kind, e.g. vm"),
        ("resource_id" = Uuid, Path, description = "The resource's id"),
    ),
    request_body = WriteResourceRequest,
    responses(
        (status = 200, description = "Renamed; nothing to apply", body = Accepted),
        (status = 202, description = "Accepted; watch the operation", body = Accepted),
        (status = 400, description = "The request cannot be used", body = ErrorView),
        (status = 403, description = "Viewers cannot change", body = ErrorView),
        (status = 404, description = "Not a member, unknown kind or resource", body = ErrorView),
        (status = 409, description = "The name is taken, or the resource is being deleted", body = ErrorView),
        (status = 422, description = "The spec is refused", body = ErrorView),
        (status = 501, description = "The server cannot change this kind yet", body = ErrorView),
    )
)]
pub async fn update_resource(
    State(state): State<AppState>,
    caller: Caller,
    Path((project, kind, id)): Path<(Uuid, String, Uuid)>,
    Json(body): Json<WriteResourceRequest>,
) -> ApiResult<(StatusCode, Json<Accepted>)> {
    let pool = state.db().pool();
    let member = project_member(pool, &caller, project).await?;
    member.require_write()?;
    require_kind(pool, &kind).await?;
    if body.name.is_none() && body.spec.is_none() {
        return Err(Error::BadRequest("give a name, a spec or both").into());
    }
    load_resource(pool, project, &kind, id).await?;
    if let Some(name) = &body.name
        && !is_valid_name(name)
    {
        return Err(ApiError::Name(
            StatusCode::BAD_REQUEST,
            "a name is 1-63 characters: lower-case letters, digits and dashes, not starting or ending with a dash",
        ));
    }
    let store = match &body.spec {
        Some(_) => Some(store_for(&state, &kind)?),
        None => None,
    };
    if let (Some(store), Some(spec)) = (store, &body.spec) {
        let old = store.read(pool, id).await?;
        store.validate(pool, project, spec, old.as_ref()).await?;
    }

    let mut tx = pool.begin().await?;
    let current = lock_resource(&mut tx, project, &kind, id).await?;
    if current.deleting_at.is_some() {
        return Err(Error::Conflict("the resource is being deleted").into());
    }
    // The name is the only column a rename changes: no generation bump, no job.
    sqlx::query("update resources set name = coalesce($2, name), updated_at = now() where id = $1")
        .bind(id)
        .bind(&body.name)
        .execute(&mut *tx)
        .await
        .map_err(name_error)?;
    let mut operation_id = None;
    if let (Some(store), Some(spec)) = (store, &body.spec) {
        store.update(&mut tx, id, spec).await?;
        let resource: ResourceView = sqlx::query_as(concat!(
            "update resources set generation = generation + 1, \
             phase = case when phase = 'pending' then phase else 'updating' end \
             where id = $1 returning ",
            cols!(),
            ""
        ))
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
        let op =
            insert_operation(&mut tx, &member, &resource, "update", resource.generation).await?;
        enqueue_reconcile(&mut tx, id, op).await?;
        operation_id = Some(op);
    }
    tx.commit().await?;
    let status = if operation_id.is_some() {
        StatusCode::ACCEPTED
    } else {
        StatusCode::OK
    };
    Ok((
        status,
        Json(Accepted {
            resource_id: id,
            operation_id,
        }),
    ))
}

/// `DELETE /api/projects/{id}/{kind}/{resource_id}` request deletion; answers `202`.
///
/// The engine deletes owned children first (ARC-08). Asking twice returns
/// the first delete operation.
#[utoipa::path(
    delete,
    path = "/api/projects/{id}/{kind}/{resource_id}",
    tag = "resources",
    params(
        ("id" = Uuid, Path, description = "The project's id"),
        ("kind" = String, Path, description = "The resource kind, e.g. vm"),
        ("resource_id" = Uuid, Path, description = "The resource's id"),
    ),
    responses(
        (status = 202, description = "Accepted; watch the operation", body = Accepted),
        (status = 403, description = "Viewers cannot delete", body = ErrorView),
        (status = 404, description = "Not a member, unknown kind or resource", body = ErrorView),
    )
)]
pub async fn delete_resource(
    State(state): State<AppState>,
    caller: Caller,
    Path((project, kind, id)): Path<(Uuid, String, Uuid)>,
) -> ApiResult<(StatusCode, Json<Accepted>)> {
    let pool = state.db().pool();
    let member = project_member(pool, &caller, project).await?;
    member.require_write()?;
    require_kind(pool, &kind).await?;
    let accepted = |operation_id| {
        (
            StatusCode::ACCEPTED,
            Json(Accepted {
                resource_id: id,
                operation_id: Some(operation_id),
            }),
        )
    };
    let mut tx = pool.begin().await?;
    // The row lock makes concurrent deletes take turns: the second sees
    // `deleting_at` and returns the first one's operation.
    let current = lock_resource(&mut tx, project, &kind, id).await?;
    if current.deleting_at.is_some() {
        let earlier: Option<(Uuid,)> = sqlx::query_as(
            "select id from operations where resource_id = $1 and action = 'delete' \
             order by created_at desc, id desc limit 1",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some((op,)) = earlier {
            return Ok(accepted(op));
        }
    }
    let resource: ResourceView = sqlx::query_as(concat!(
        "update resources set phase = 'deleting', deleting_at = coalesce(deleting_at, now()), \
         updated_at = now() where id = $1 returning ",
        cols!(),
        ""
    ))
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    let op = insert_operation(&mut tx, &member, &resource, "delete", resource.generation).await?;
    enqueue_reconcile(&mut tx, id, op).await?;
    tx.commit().await?;
    Ok(accepted(op))
}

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
    let steps = sqlx::query_as(
        "select seq, name, started_at, finished_at, outcome::text as outcome \
         from operation_steps where operation_id = $1 order by seq",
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
