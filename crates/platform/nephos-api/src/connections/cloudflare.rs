//! The Cloudflare connection handlers: create, list, delete, sync, and the
//! zone settings (default zone, project zone limits).
//!
//! The API token is verified against Cloudflare before it is stored, stored
//! encrypted through [`nephos_store::cloudflare`], and never returned or
//! logged. `NEPHOS_CLOUDFLARE_API_BASE` overrides the API base URL (tests
//! point it at a fake server); unset means Cloudflare's real API.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use cf_client::{CfClient, Error as CfError};
use nephos_store::cloudflare as store;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::AppState;
use crate::auth::Caller;

use super::ConnectionError;

/// Path of `GET|POST /api/admin/connections/cloudflare`.
pub const CONNECTIONS_PATH: &str = "/api/admin/connections/cloudflare";
/// Path of `DELETE /api/admin/connections/cloudflare/{id}`.
pub const CONNECTION_PATH: &str = "/api/admin/connections/cloudflare/{id}";
/// Path of `POST /api/admin/connections/cloudflare/{id}/sync`.
pub const SYNC_PATH: &str = "/api/admin/connections/cloudflare/{id}/sync";
/// Path of `PUT /api/admin/cloudflare-zones/{id}/default`.
pub const ZONE_DEFAULT_PATH: &str = "/api/admin/cloudflare-zones/{id}/default";
/// Path of `PUT /api/admin/projects/{id}/cloudflare-zones`.
pub const PROJECT_ZONES_PATH: &str = "/api/admin/projects/{id}/cloudflare-zones";

/// Body of `POST /api/admin/connections/cloudflare`.
#[derive(Debug, Deserialize, ToSchema)]
pub struct CreateCloudflareConnectionRequest {
    /// Name for the connection, unique across connections.
    pub name: String,
    /// The Cloudflare account id the token belongs to.
    pub account_id: String,
    /// A Cloudflare API token scoped to Cloudflare Tunnel and DNS edit.
    /// It is stored encrypted and never returned again.
    pub api_token: String,
}

/// Body of `PUT /api/admin/projects/{id}/cloudflare-zones`.
#[derive(Debug, Deserialize, ToSchema)]
pub struct SetProjectCloudflareZonesRequest {
    /// The zones the project may use. An empty list falls back to the
    /// global default zone.
    pub zone_ids: Vec<Uuid>,
}

/// A Cloudflare zone as the API returns it.
#[derive(Debug, Serialize, ToSchema)]
pub struct ZoneView {
    /// Permanent id (UUIDv7, AD-09); the other zone routes take this id.
    pub id: Uuid,
    /// The zone name, e.g. `example.com`.
    pub name: String,
    /// Whether this is the global default zone.
    pub is_default: bool,
}

impl From<&store::ZoneRow> for ZoneView {
    fn from(zone: &store::ZoneRow) -> Self {
        Self {
            id: zone.id,
            name: zone.name.clone(),
            is_default: zone.is_default,
        }
    }
}

/// A Cloudflare connection as the API returns it: metadata and zones,
/// never the token.
#[derive(Debug, Serialize, ToSchema)]
pub struct ConnectionView {
    /// Permanent id (UUIDv7, AD-09).
    pub id: Uuid,
    /// The name the administrator gave the connection.
    pub name: String,
    /// The Cloudflare account id the token belongs to.
    pub account_id: String,
    /// The connection's zones, in name order.
    pub zones: Vec<ZoneView>,
}

impl ConnectionView {
    /// The view of one connection, with its zones picked from the full list.
    fn from_row(connection: &store::Connection, zones: &[store::ZoneRow]) -> Self {
        Self {
            id: connection.id,
            name: connection.name.clone(),
            account_id: connection.account_id.clone(),
            zones: zones
                .iter()
                .filter(|zone| zone.connection_id == connection.id)
                .map(ZoneView::from)
                .collect(),
        }
    }
}

/// The Cloudflare client for a token: the real API, or the configured base
/// URL override (tests point it at a fake server).
fn cf_client(state: &AppState, token: &str) -> Result<CfClient, ConnectionError> {
    let client = match state.cloudflare_api_base() {
        Some(base) => CfClient::with_base_url(base, token),
        None => CfClient::new(token),
    };
    client.map_err(|error: CfError| {
        tracing::warn!(error = %error, "could not set up the Cloudflare client");
        ConnectionError::from(error)
    })
}

/// The zones as the store's `sync_zones` takes them: (Cloudflare zone id, name).
fn zone_pairs(zones: &[cf_client::Zone]) -> Vec<(String, String)> {
    zones
        .iter()
        .map(|zone| (zone.id.clone(), zone.name.clone()))
        .collect()
}

/// `GET /api/admin/connections/cloudflare` — every connection with its zones
/// (administrators). The token is never part of the answer.
#[utoipa::path(
    get,
    path = CONNECTIONS_PATH,
    tag = "connections",
    responses(
        (status = 200, description = "The connections with their zones", body = Vec<ConnectionView>),
        (status = 401, description = "Not signed in", body = crate::auth::ErrorView),
        (status = 403, description = "Only administrators may list connections", body = crate::auth::ErrorView),
    )
)]
pub async fn list_connections(
    State(state): State<AppState>,
    caller: Caller,
) -> Result<Json<Vec<ConnectionView>>, ConnectionError> {
    caller.require_admin()?;
    let pool = state.db().pool();
    let connections = store::list_connections(pool).await?;
    let zones = store::list_zones(pool).await?;
    Ok(Json(
        connections
            .iter()
            .map(|connection| ConnectionView::from_row(connection, &zones))
            .collect(),
    ))
}

/// `POST /api/admin/connections/cloudflare` — verify the token against
/// Cloudflare, store it encrypted and fetch the zones (administrators).
/// Nothing is stored unless Cloudflare accepts the token and sees zones.
#[utoipa::path(
    post,
    path = CONNECTIONS_PATH,
    tag = "connections",
    request_body = CreateCloudflareConnectionRequest,
    responses(
        (status = 201, description = "The stored connection with its zones", body = ConnectionView),
        (status = 400, description = "Cloudflare rejected the token or it sees no zones", body = crate::auth::ErrorView),
        (status = 401, description = "Not signed in", body = crate::auth::ErrorView),
        (status = 403, description = "Only administrators may create connections", body = crate::auth::ErrorView),
        (status = 409, description = "The connection name is already taken", body = crate::auth::ErrorView),
        (status = 503, description = "The secrets store is not configured", body = crate::auth::ErrorView),
    )
)]
pub async fn create_connection(
    State(state): State<AppState>,
    caller: Caller,
    Json(request): Json<CreateCloudflareConnectionRequest>,
) -> Result<(StatusCode, Json<ConnectionView>), ConnectionError> {
    caller.require_admin()?;
    let Some(secrets) = state.secrets() else {
        return Err(ConnectionError::NoSecrets);
    };
    let client = cf_client(&state, &request.api_token)?;
    client.verify_token().await.map_err(|error| {
        tracing::warn!(error = %error, "Cloudflare could not verify the connection token");
        ConnectionError::from(error)
    })?;
    let cf_zones = client.list_zones(&request.account_id).await.map_err(|error| {
        tracing::warn!(error = %error, "Cloudflare could not list zones for the new connection");
        ConnectionError::from(error)
    })?;
    if cf_zones.is_empty() {
        return Err(ConnectionError::NoZones);
    }
    let pool = state.db().pool();
    let connection = store::create_connection(
        pool,
        secrets,
        &request.name,
        &request.account_id,
        &request.api_token,
    )
    .await?;
    store::sync_zones(pool, connection.id, &zone_pairs(&cf_zones)).await?;
    tracing::info!(connection_id = %connection.id, "Cloudflare connection created");
    let view = ConnectionView::from_row(&connection, &store::list_zones(pool).await?);
    Ok((StatusCode::CREATED, Json(view)))
}

/// `DELETE /api/admin/connections/cloudflare/{id}` — remove a connection,
/// its zones, the project limits that pointed at them and the encrypted
/// token (administrators). A connection with published routes is refused
/// with the store's conflict message.
#[utoipa::path(
    delete,
    path = CONNECTION_PATH,
    tag = "connections",
    params(("id" = Uuid, Path, description = "The connection to delete")),
    responses(
        (status = 204, description = "The connection was deleted"),
        (status = 401, description = "Not signed in", body = crate::auth::ErrorView),
        (status = 403, description = "Only administrators may delete connections", body = crate::auth::ErrorView),
        (status = 404, description = "No connection with this id", body = crate::auth::ErrorView),
        (status = 409, description = "The connection has published routes", body = crate::auth::ErrorView),
        (status = 503, description = "The secrets store is not configured", body = crate::auth::ErrorView),
    )
)]
pub async fn delete_connection(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, ConnectionError> {
    caller.require_admin()?;
    let Some(secrets) = state.secrets() else {
        return Err(ConnectionError::NoSecrets);
    };
    let deleted = store::delete_connection(state.db().pool(), secrets, id).await?;
    if !deleted {
        return Err(ConnectionError::ConnectionNotFound);
    }
    tracing::info!(connection_id = %id, "Cloudflare connection deleted");
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /api/admin/connections/cloudflare/{id}/sync` — re-read the zones
/// the connection's token sees (administrators). Zones that disappeared are
/// pruned unless a published route still uses them.
#[utoipa::path(
    post,
    path = SYNC_PATH,
    tag = "connections",
    params(("id" = Uuid, Path, description = "The connection to sync")),
    responses(
        (status = 200, description = "The connection with its re-read zones", body = ConnectionView),
        (status = 400, description = "Cloudflare rejected the token", body = crate::auth::ErrorView),
        (status = 401, description = "Not signed in", body = crate::auth::ErrorView),
        (status = 403, description = "Only administrators may sync connections", body = crate::auth::ErrorView),
        (status = 404, description = "No connection with this id", body = crate::auth::ErrorView),
        (status = 503, description = "The secrets store is not configured", body = crate::auth::ErrorView),
    )
)]
pub async fn sync_connection(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<Uuid>,
) -> Result<Json<ConnectionView>, ConnectionError> {
    caller.require_admin()?;
    let Some(secrets) = state.secrets() else {
        return Err(ConnectionError::NoSecrets);
    };
    let pool = state.db().pool();
    let Some(connection) = store::list_connections(pool)
        .await?
        .into_iter()
        .find(|connection| connection.id == id)
    else {
        return Err(ConnectionError::ConnectionNotFound);
    };
    let Some(token) = store::connection_token(pool, secrets, id).await? else {
        return Err(ConnectionError::ConnectionNotFound);
    };
    let client = cf_client(&state, &token)?;
    let cf_zones = client
        .list_zones(&connection.account_id)
        .await
        .map_err(|error| {
            tracing::warn!(error = %error, "Cloudflare could not list zones during sync");
            ConnectionError::from(error)
        })?;
    store::sync_zones(pool, id, &zone_pairs(&cf_zones)).await?;
    let zones = store::list_zones(pool).await?;
    Ok(Json(ConnectionView::from_row(&connection, &zones)))
}

/// `PUT /api/admin/cloudflare-zones/{id}/default` — pick the global default
/// zone (administrators). The previous default loses the flag.
#[utoipa::path(
    put,
    path = ZONE_DEFAULT_PATH,
    tag = "connections",
    params(("id" = Uuid, Path, description = "The zone to make default")),
    responses(
        (status = 204, description = "The zone is now the default"),
        (status = 401, description = "Not signed in", body = crate::auth::ErrorView),
        (status = 403, description = "Only administrators may set the default zone", body = crate::auth::ErrorView),
        (status = 404, description = "No zone with this id", body = crate::auth::ErrorView),
    )
)]
pub async fn set_default_zone(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, ConnectionError> {
    caller.require_admin()?;
    let found = store::set_default_zone(state.db().pool(), id).await?;
    if !found {
        return Err(ConnectionError::ZoneNotFound);
    }
    Ok(StatusCode::NO_CONTENT)
}

/// `PUT /api/admin/projects/{id}/cloudflare-zones` — replace the zones a
/// project may use (administrators). An empty list falls back to the global
/// default zone. Unknown projects and zones are refused before the store's
/// foreign keys would turn them into a server error.
#[utoipa::path(
    put,
    path = PROJECT_ZONES_PATH,
    tag = "connections",
    params(("id" = Uuid, Path, description = "The project whose zones to limit")),
    request_body = SetProjectCloudflareZonesRequest,
    responses(
        (status = 204, description = "The project's zone limits were replaced"),
        (status = 401, description = "Not signed in", body = crate::auth::ErrorView),
        (status = 403, description = "Only administrators may change zone limits", body = crate::auth::ErrorView),
        (status = 404, description = "No active project or zone with this id", body = crate::auth::ErrorView),
    )
)]
pub async fn set_project_zones(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<Uuid>,
    Json(request): Json<SetProjectCloudflareZonesRequest>,
) -> Result<StatusCode, ConnectionError> {
    caller.require_admin()?;
    let pool = state.db().pool();
    let project: Option<Uuid> =
        sqlx::query_scalar("select id from projects where id = $1 and deleting_at is null")
            .bind(id)
            .fetch_optional(pool)
            .await?;
    if project.is_none() {
        return Err(ConnectionError::ProjectNotFound);
    }
    let requested: std::collections::HashSet<&Uuid> = request.zone_ids.iter().collect();
    let known: Vec<Uuid> = sqlx::query_scalar("select id from cloudflare_zones where id = any($1)")
        .bind(request.zone_ids.as_slice())
        .fetch_all(pool)
        .await?;
    if known.len() != requested.len() {
        return Err(ConnectionError::ZoneNotFound);
    }
    store::set_project_zones(pool, id, &request.zone_ids).await?;
    Ok(StatusCode::NO_CONTENT)
}
