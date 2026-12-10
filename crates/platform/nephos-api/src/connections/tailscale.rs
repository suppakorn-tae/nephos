//! The Tailscale connection handlers: create, list and delete.
//!
//! The OAuth client secret is verified against Tailscale before it is
//! stored, stored encrypted through [`nephos_store::tailscale`] (NFR-02),
//! and never returned or logged. `NEPHOS_TAILSCALE_API_BASE` overrides the
//! API base URL (tests point it at a fake server); unset means Tailscale's
//! real API.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use nephos_store::tailscale as store;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use ts_client::TsClient;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::AppState;
use crate::auth::Caller;

use super::ConnectionError;

/// Path of `GET|POST /api/admin/connections/tailscale`.
pub const CONNECTIONS_PATH: &str = "/api/admin/connections/tailscale";
/// Path of `DELETE /api/admin/connections/tailscale/{id}`.
pub const CONNECTION_PATH: &str = "/api/admin/connections/tailscale/{id}";

/// Body of `POST /api/admin/connections/tailscale`.
#[derive(Debug, Deserialize, ToSchema)]
pub struct CreateTailscaleConnectionRequest {
    /// Name for the connection, unique across connections.
    pub name: String,
    /// The tailnet the OAuth client belongs to, e.g. `example.com`.
    pub tailnet: String,
    /// The Tailscale OAuth client id.
    pub oauth_client_id: String,
    /// The Tailscale OAuth client secret, scoped to the `devices` and
    /// `auth_keys` scopes. It is stored encrypted and never returned again.
    pub oauth_client_secret: String,
    /// The device tag the tailnet provisions nodes with; defaults to
    /// `tag:nephos`.
    pub device_tag: Option<String>,
    /// The project this connection serves; unset means the one global
    /// connection every project without its own falls back to.
    pub project_id: Option<Uuid>,
}

/// A Tailscale connection as the API returns it: metadata, never the secret.
///
/// Named `TailscaleConnectionView` rather than `ConnectionView` because the
/// OpenAPI component names are shared and the Cloudflare connection already
/// owns the plain `ConnectionView` name.
#[derive(Debug, Serialize, ToSchema)]
pub struct TailscaleConnectionView {
    /// Permanent id (UUIDv7, AD-09); the delete route takes this id.
    pub id: Uuid,
    /// The name the administrator gave the connection.
    pub name: String,
    /// The tailnet the OAuth client belongs to.
    pub tailnet: String,
    /// The Tailscale OAuth client id.
    pub oauth_client_id: String,
    /// The device tag nodes are provisioned with, e.g. `tag:nephos`.
    pub device_tag: String,
    /// The project this connection serves; null is the global connection.
    pub project_id: Option<Uuid>,
    /// When the connection was created (UTC, AD-11).
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
}

impl From<&store::Connection> for TailscaleConnectionView {
    fn from(connection: &store::Connection) -> Self {
        Self {
            id: connection.id,
            name: connection.name.clone(),
            tailnet: connection.tailnet.clone(),
            oauth_client_id: connection.oauth_client_id.clone(),
            device_tag: connection.device_tag.clone(),
            project_id: connection.project_id,
            created_at: connection.created_at,
        }
    }
}

/// The Tailscale client for an OAuth secret: the real API, or the configured
/// base URL override (tests point it at a fake server).
fn ts_client(
    state: &AppState,
    tailnet: &str,
    client_id: &str,
    client_secret: &str,
) -> Result<TsClient, ConnectionError> {
    let client = match state.tailscale_api_base() {
        Some(base) => TsClient::with_base_url(base, tailnet, client_id, client_secret),
        None => TsClient::new(tailnet, client_id, client_secret),
    };
    client.map_err(|error: ts_client::Error| {
        tracing::warn!(error = %error, "could not set up the Tailscale client");
        ConnectionError::from(error)
    })
}

/// `GET /api/admin/connections/tailscale` — every connection (administrators).
/// The OAuth secret is never part of the answer.
#[utoipa::path(
    get,
    path = CONNECTIONS_PATH,
    tag = "connections",
    // Explicit: utoipa derives the operationId from the fn name, which the
    // Cloudflare handlers already use; the document needs unique ids.
    operation_id = "list_tailscale_connections",
    responses(
        (status = 200, description = "The connections", body = Vec<TailscaleConnectionView>),
        (status = 401, description = "Not signed in", body = crate::auth::ErrorView),
        (status = 403, description = "Only administrators may list connections", body = crate::auth::ErrorView),
    )
)]
pub async fn list_connections(
    State(state): State<AppState>,
    caller: Caller,
) -> Result<Json<Vec<TailscaleConnectionView>>, ConnectionError> {
    caller.require_admin()?;
    let connections = store::list_connections(state.db().pool()).await?;
    Ok(Json(
        connections
            .iter()
            .map(TailscaleConnectionView::from)
            .collect(),
    ))
}

/// `POST /api/admin/connections/tailscale` — verify the OAuth client against
/// Tailscale, then store it encrypted (administrators). Nothing is stored
/// unless Tailscale accepts the client.
#[utoipa::path(
    post,
    path = CONNECTIONS_PATH,
    tag = "connections",
    operation_id = "create_tailscale_connection",
    request_body = CreateTailscaleConnectionRequest,
    responses(
        (status = 201, description = "The stored connection", body = TailscaleConnectionView),
        (status = 400, description = "Tailscale rejected the OAuth client", body = crate::auth::ErrorView),
        (status = 401, description = "Not signed in", body = crate::auth::ErrorView),
        (status = 403, description = "Only administrators may create connections", body = crate::auth::ErrorView),
        (status = 409, description = "The name, project or global slot is taken", body = crate::auth::ErrorView),
        (status = 503, description = "The secrets store is not configured", body = crate::auth::ErrorView),
    )
)]
pub async fn create_connection(
    State(state): State<AppState>,
    caller: Caller,
    Json(request): Json<CreateTailscaleConnectionRequest>,
) -> Result<(StatusCode, Json<TailscaleConnectionView>), ConnectionError> {
    caller.require_admin()?;
    let Some(secrets) = state.secrets() else {
        return Err(ConnectionError::NoSecrets);
    };
    let client = ts_client(
        &state,
        &request.tailnet,
        &request.oauth_client_id,
        &request.oauth_client_secret,
    )?;
    client.check().await.map_err(|error| {
        tracing::warn!(
            error = %error,
            "Tailscale could not verify the connection's OAuth client"
        );
        ConnectionError::from(error)
    })?;
    let connection = store::create_connection(
        state.db().pool(),
        secrets,
        &request.name,
        &request.tailnet,
        &request.oauth_client_id,
        &request.oauth_client_secret,
        request.device_tag.as_deref(),
        request.project_id,
    )
    .await?;
    tracing::info!(connection_id = %connection.id, "Tailscale connection created");
    Ok((
        StatusCode::CREATED,
        Json(TailscaleConnectionView::from(&connection)),
    ))
}

/// `DELETE /api/admin/connections/tailscale/{id}` — remove a connection and
/// its encrypted secret (administrators). A connection Tailscale nodes still
/// use is refused with the store's conflict message.
#[utoipa::path(
    delete,
    path = CONNECTION_PATH,
    tag = "connections",
    operation_id = "delete_tailscale_connection",
    params(("id" = Uuid, Path, description = "The connection to delete")),
    responses(
        (status = 204, description = "The connection was deleted"),
        (status = 401, description = "Not signed in", body = crate::auth::ErrorView),
        (status = 403, description = "Only administrators may delete connections", body = crate::auth::ErrorView),
        (status = 404, description = "No connection with this id", body = crate::auth::ErrorView),
        (status = 409, description = "The connection has Tailscale nodes", body = crate::auth::ErrorView),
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
    tracing::info!(connection_id = %id, "Tailscale connection deleted");
    Ok(StatusCode::NO_CONTENT)
}
