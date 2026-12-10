//! Administrator routes for pseudo-public IPv4 pools and their exclusions.

use std::net::Ipv4Addr;

use axum::extract::{Path, Request, State};
use axum::http::StatusCode;
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, put};
use axum::{Json, Router};
use nephos_store::ip_pools::{self as store, NewPool, Pool};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::AppState;
use crate::auth::{self, Caller, ErrorView};

const POOLS_PATH: &str = "/api/admin/ip-pools";
const POOL_PATH: &str = "/api/admin/ip-pools/{id}";

/// A pseudo-public IP pool with its current usage and allocatable capacity.
#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct IpPoolView {
    id: Uuid,
    name: String,
    /// IPv4 subnet in CIDR notation.
    subnet: String,
    /// First IPv4 address in the range, inclusive.
    range_start: String,
    /// Last IPv4 address in the range, inclusive.
    range_end: String,
    gateway: String,
    #[schema(required = true)]
    vlan_id: Option<u16>,
    enabled: bool,
    exclusions: Vec<String>,
    /// Number of addresses currently held, including detached addresses.
    used: i64,
    /// Number of addresses in the range after exclusions.
    size: i64,
}

impl From<Pool> for IpPoolView {
    fn from(pool: Pool) -> Self {
        Self {
            id: pool.id,
            name: pool.name,
            subnet: pool.subnet.to_string(),
            range_start: pool.range_start.to_string(),
            range_end: pool.range_end.to_string(),
            gateway: pool.gateway.to_string(),
            vlan_id: pool.vlan_id,
            enabled: pool.enabled,
            exclusions: pool
                .exclusions
                .into_iter()
                .map(|ip| ip.to_string())
                .collect(),
            used: pool.used,
            size: pool.size,
        }
    }
}

/// A pool definition. New pools are enabled by default.
#[derive(Debug, Deserialize, ToSchema)]
pub(crate) struct CreateIpPoolRequest {
    name: String,
    /// IPv4 subnet in CIDR notation.
    subnet: String,
    range_start: String,
    range_end: String,
    gateway: String,
    #[schema(minimum = 1, maximum = 4094)]
    vlan_id: Option<i64>,
    /// IPv4 addresses to exclude from allocation. Defaults to an empty list.
    #[serde(default)]
    exclusions: Vec<String>,
}

/// A replacement pool definition. The subnet must match the existing pool.
#[derive(Debug, Deserialize, ToSchema)]
pub(crate) struct UpdateIpPoolRequest {
    #[serde(flatten)]
    pool: CreateIpPoolRequest,
    enabled: bool,
}

impl TryFrom<CreateIpPoolRequest> for NewPool {
    type Error = store::Error;

    fn try_from(body: CreateIpPoolRequest) -> store::Result<Self> {
        let vlan_id = match body.vlan_id {
            Some(vlan_id @ 1..=4094) => Some(vlan_id as u16),
            Some(_) => {
                return Err(store::Error::Invalid(
                    "IP pool VLAN must be between 1 and 4094".into(),
                ));
            }
            None => None,
        };
        let subnet = body
            .subnet
            .parse()
            .map_err(|_| store::Error::Invalid("subnet must be an IPv4 CIDR".into()))?;
        Ok(Self {
            name: body.name,
            subnet,
            range_start: parse_address(&body.range_start, "range_start")?,
            range_end: parse_address(&body.range_end, "range_end")?,
            gateway: parse_address(&body.gateway, "gateway")?,
            vlan_id,
            exclusions: body
                .exclusions
                .iter()
                .map(|address| parse_address(address, "each exclusion"))
                .collect::<store::Result<_>>()?,
        })
    }
}

fn parse_address(address: &str, field: &str) -> store::Result<Ipv4Addr> {
    address
        .parse()
        .map_err(|_| store::Error::Invalid(format!("{field} must be an IPv4 address")))
}

pub(crate) struct PoolError(store::Error);

impl From<store::Error> for PoolError {
    fn from(error: store::Error) -> Self {
        Self(error)
    }
}

impl IntoResponse for PoolError {
    fn into_response(self) -> Response {
        let (status, error) = match self.0 {
            store::Error::Invalid(message) => (StatusCode::BAD_REQUEST, message),
            store::Error::Conflict(message) => (StatusCode::CONFLICT, message),
            store::Error::NotFound => (StatusCode::NOT_FOUND, self.0.to_string()),
            store::Error::Sql(error) => return auth::Error::from(error).into_response(),
        };
        (status, Json(ErrorView { error })).into_response()
    }
}

pub(crate) fn router(state: AppState) -> Router<AppState> {
    Router::new()
        .route(POOLS_PATH, get(list_pools).post(create_pool))
        .route(POOL_PATH, put(update_pool).delete(delete_pool))
        .route_layer(middleware::from_fn_with_state(state.clone(), require_admin))
        .route_layer(middleware::from_fn_with_state(state, auth::resolve_caller))
}

async fn require_admin(
    caller: Caller,
    request: Request,
    next: Next,
) -> Result<Response, auth::Error> {
    caller.require_admin()?;
    Ok(next.run(request).await)
}

/// List pseudo-public IP pools.
#[utoipa::path(
    get,
    path = "/api/admin/ip-pools",
    tag = "admin",
    responses(
        (status = 200, description = "All IP pools", body = Vec<IpPoolView>),
        (status = 401, description = "Not signed in", body = ErrorView),
        (status = 403, description = "Not an administrator", body = ErrorView),
    )
)]
pub(crate) async fn list_pools(
    State(state): State<AppState>,
) -> Result<Json<Vec<IpPoolView>>, PoolError> {
    let pools = store::list_pools(state.db().pool()).await?;
    Ok(Json(pools.into_iter().map(IpPoolView::from).collect()))
}

/// Create an enabled pseudo-public IP pool.
#[utoipa::path(
    post,
    path = "/api/admin/ip-pools",
    tag = "admin",
    request_body = CreateIpPoolRequest,
    responses(
        (status = 201, description = "The created IP pool", body = IpPoolView),
        (status = 400, description = "Invalid pool definition", body = ErrorView),
        (status = 401, description = "Not signed in", body = ErrorView),
        (status = 403, description = "Not an administrator", body = ErrorView),
        (status = 409, description = "Pool name or subnet already exists", body = ErrorView),
    )
)]
pub(crate) async fn create_pool(
    State(state): State<AppState>,
    Json(body): Json<CreateIpPoolRequest>,
) -> Result<(StatusCode, Json<IpPoolView>), PoolError> {
    let definition = NewPool::try_from(body)?;
    let pool = store::create_pool(state.db().pool(), &definition).await?;
    Ok((StatusCode::CREATED, Json(pool.into())))
}

/// Replace a pseudo-public IP pool definition and its exclusions.
#[utoipa::path(
    put,
    path = "/api/admin/ip-pools/{id}",
    tag = "admin",
    params(("id" = Uuid, Path, description = "IP pool ID")),
    request_body = UpdateIpPoolRequest,
    responses(
        (status = 200, description = "The updated IP pool", body = IpPoolView),
        (status = 400, description = "Invalid pool definition", body = ErrorView),
        (status = 401, description = "Not signed in", body = ErrorView),
        (status = 403, description = "Not an administrator", body = ErrorView),
        (status = 404, description = "IP pool not found", body = ErrorView),
        (status = 409, description = "Pool name is taken or the change conflicts with a held address", body = ErrorView),
    )
)]
pub(crate) async fn update_pool(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    Json(body): Json<UpdateIpPoolRequest>,
) -> Result<Json<IpPoolView>, PoolError> {
    let definition = NewPool::try_from(body.pool)?;
    let pool = store::update_pool(state.db().pool(), id, &definition, body.enabled).await?;
    Ok(Json(pool.into()))
}

/// Delete an unused pseudo-public IP pool.
#[utoipa::path(
    delete,
    path = "/api/admin/ip-pools/{id}",
    tag = "admin",
    params(("id" = Uuid, Path, description = "IP pool ID")),
    responses(
        (status = 204, description = "IP pool deleted"),
        (status = 401, description = "Not signed in", body = ErrorView),
        (status = 403, description = "Not an administrator", body = ErrorView),
        (status = 404, description = "IP pool not found", body = ErrorView),
        (status = 409, description = "Pool has addresses in use", body = ErrorView),
    )
)]
pub(crate) async fn delete_pool(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, PoolError> {
    if !store::delete_pool(state.db().pool(), id).await? {
        return Err(store::Error::NotFound.into());
    }
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
#[path = "ip_pools_tests.rs"]
mod tests;
