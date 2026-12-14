//! Read-only lists the Create Virtual Machine form needs (issue #191): shapes, storage classes, hosts and a project's subnets.
//!
//! - `GET /api/shapes`: every shape series with its shapes (any signed-in user).
//! - `GET /api/storage-classes`: the storage classes, the default marked (any signed-in user).
//! - `GET /api/hosts`: the hosts the "Advanced" picker offers (VM-10). Administrators
//!   only, because only they may pin a VM to a host until #190 is decided.
//! - `GET /api/projects/{id}/subnets`: the project's subnets with their VPC and CIDR
//!   (project members; others get `404`).

pub(crate) mod addons;

use axum::extract::{Path, State};
use axum::routing::get;
use axum::{Json, Router};
use nephos_store::shapes as store_shapes;
use serde::Serialize;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::AppState;
use crate::auth::shapes::ShapeSeriesView;
use crate::auth::{Caller, Error, ErrorView, project_member, resolve_caller};

/// Path of `GET /api/shapes`.
pub const SHAPES_PATH: &str = "/api/shapes";
/// Path of `GET /api/storage-classes`.
pub const STORAGE_CLASSES_PATH: &str = "/api/storage-classes";
/// Path of `GET /api/hosts`.
pub const HOSTS_PATH: &str = "/api/hosts";
/// Path of `GET /api/projects/{id}/subnets`.
pub const SUBNETS_PATH: &str = "/api/projects/{id}/subnets";

/// A storage class a boot disk can go on (STO-09).
#[derive(Debug, Serialize, ToSchema, sqlx::FromRow)]
pub struct StorageClassView {
    /// Permanent id (UUIDv7).
    pub id: Uuid,
    /// The class name (`fast`, `bulk`, ...).
    pub name: String,
    /// What the class is for, if described.
    pub description: Option<String>,
    /// Whether Create VM pre-selects it.
    pub is_default: bool,
}

/// A host the "Advanced" picker may offer (VM-10).
#[derive(Debug, Serialize, ToSchema, sqlx::FromRow)]
pub struct HostView {
    /// Permanent id (UUIDv7); the value of `pinned_host_id`.
    pub id: Uuid,
    /// The host name.
    pub name: String,
    /// Hardware threads.
    pub cpu_threads: i16,
    /// Physical memory, MiB.
    pub memory_mib: i64,
    /// Whether the host is in maintenance and takes no new VMs.
    pub maintenance: bool,
}

/// A subnet of a project, for the network picker.
#[derive(Debug, Serialize, ToSchema, sqlx::FromRow)]
pub struct SubnetView {
    /// The subnet's resource id; the value of the VM's `subnet_id`.
    pub id: Uuid,
    /// The subnet's name.
    pub name: String,
    /// The VPC it belongs to.
    pub vpc_id: Uuid,
    /// The VPC's name.
    pub vpc_name: String,
    /// The subnet's range, e.g. `172.16.5.0/24`.
    pub cidr: String,
    /// Whether VMs on it can reach the internet.
    pub internet_access: bool,
    /// Lifecycle phase of the subnet resource.
    pub phase: String,
}

/// Builds the catalog sub-router; every route needs a signed-in caller.
pub fn router(state: AppState) -> Router<AppState> {
    Router::new()
        .route(SHAPES_PATH, get(list_shapes))
        .route(STORAGE_CLASSES_PATH, get(list_storage_classes))
        .route(HOSTS_PATH, get(list_hosts))
        .route(SUBNETS_PATH, get(list_subnets))
        .merge(addons::router())
        .layer(axum::middleware::from_fn_with_state(state, resolve_caller))
}

/// `GET /api/shapes` shapes and their series, for any signed-in user.
#[utoipa::path(
    get,
    path = "/api/shapes",
    tag = "compute",
    // Explicit: utoipa derives the operationId from the fn name, which the
    // admin handler in auth/shapes also uses; the document needs unique ids.
    operation_id = "list_shapes",
    responses(
        (status = 200, description = "All series and shapes", body = Vec<ShapeSeriesView>),
        (status = 401, description = "Not signed in", body = ErrorView),
    )
)]
pub async fn list_shapes(
    State(state): State<AppState>,
    _caller: Caller,
) -> Result<Json<Vec<ShapeSeriesView>>, Error> {
    let all = store_shapes::list_all(state.db().pool()).await?;
    Ok(Json(all.into_iter().map(ShapeSeriesView::from).collect()))
}

/// `GET /api/storage-classes` the storage classes, default marked.
#[utoipa::path(
    get,
    path = "/api/storage-classes",
    tag = "compute",
    responses(
        (status = 200, description = "The storage classes", body = Vec<StorageClassView>),
        (status = 401, description = "Not signed in", body = ErrorView),
    )
)]
pub async fn list_storage_classes(
    State(state): State<AppState>,
    _caller: Caller,
) -> Result<Json<Vec<StorageClassView>>, Error> {
    let rows = sqlx::query_as(
        "select id, name, description, is_default from storage_classes \
         order by is_default desc, name",
    )
    .fetch_all(state.db().pool())
    .await?;
    Ok(Json(rows))
}

/// `GET /api/hosts` the hosts a VM can be pinned to (administrators only).
#[utoipa::path(
    get,
    path = "/api/hosts",
    tag = "compute",
    responses(
        (status = 200, description = "The hosts", body = Vec<HostView>),
        (status = 401, description = "Not signed in", body = ErrorView),
        (status = 403, description = "Not an administrator", body = ErrorView),
    )
)]
pub async fn list_hosts(
    State(state): State<AppState>,
    caller: Caller,
) -> Result<Json<Vec<HostView>>, Error> {
    caller.require_admin()?;
    let rows = sqlx::query_as(
        "select id, name, cpu_threads, memory_mib, maintenance from hosts order by name",
    )
    .fetch_all(state.db().pool())
    .await?;
    Ok(Json(rows))
}

/// `GET /api/projects/{id}/subnets` the project's subnets with VPC and range.
#[utoipa::path(
    get,
    path = "/api/projects/{id}/subnets",
    tag = "compute",
    params(("id" = Uuid, Path, description = "The project's id")),
    responses(
        (status = 200, description = "The project's subnets", body = Vec<SubnetView>),
        (status = 401, description = "Not signed in", body = ErrorView),
        (status = 404, description = "Not a member of the project", body = ErrorView),
    )
)]
pub async fn list_subnets(
    State(state): State<AppState>,
    caller: Caller,
    Path(project): Path<Uuid>,
) -> Result<Json<Vec<SubnetView>>, Error> {
    let pool = state.db().pool();
    project_member(pool, &caller, project).await?;
    let rows = sqlx::query_as(
        "select s.id, r.name, s.vpc_id, v.name as vpc_name, s.cidr::text as cidr, \
         s.internet_access, r.phase::text as phase \
         from subnets s \
         join resources r on r.id = s.id \
         join resources v on v.id = s.vpc_id \
         where r.project_id = $1 and r.deleting_at is null \
         order by v.name, r.name",
    )
    .bind(project)
    .fetch_all(pool)
    .await?;
    Ok(Json(rows))
}
