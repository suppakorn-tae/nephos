//! Admin Cloudflare and Tailscale connection routes (CF-01, TS-01, ACC-02).
//!
//! An administrator connects a Cloudflare account: the API token is checked
//! against Cloudflare before anything is stored, then stored encrypted
//! (NFR-02) and the account's zones are fetched. The routes list and delete
//! connections, re-read a connection's zones, pick the global default zone and
//! limit a project's zones.
//!
//! - `GET|POST /api/admin/connections/cloudflare` lists and creates;
//! - `DELETE /api/admin/connections/cloudflare/{id}` removes one (409 while a
//!   published route still uses one of its zones);
//! - `POST /api/admin/connections/cloudflare/{id}/sync` re-reads the zones;
//! - `PUT /api/admin/cloudflare-zones/{id}/default` picks the default zone;
//! - `PUT /api/admin/projects/{id}/cloudflare-zones` limits a project.
//!
//! The Tailscale routes follow the same shape:
//!
//! - `GET|POST /api/admin/connections/tailscale` lists and creates; the
//!   OAuth client is checked against Tailscale before anything is stored;
//! - `DELETE /api/admin/connections/tailscale/{id}` removes one (409 while a
//!   Tailscale node still uses it).
//!
//! The token and the OAuth secret appear in no response and no log line.

mod cloudflare;

#[cfg(test)]
mod cloudflare_error_tests;

#[cfg(test)]
mod cloudflare_fake;

#[cfg(test)]
mod cloudflare_tests;

// `pub` so `crate::openapi` can reach the handlers by full path; the plain
// `ConnectionView` and `__path_*` names are already taken by the Cloudflare
// handlers re-exported above.
pub mod tailscale;

#[cfg(test)]
mod tailscale_error_tests;

#[cfg(test)]
mod tailscale_fake;

#[cfg(test)]
mod tailscale_tests;

pub use cloudflare::{
    __path_create_connection, __path_delete_connection, __path_list_connections,
    __path_set_default_zone, __path_set_project_zones, __path_sync_connection,
};
pub use cloudflare::{
    ConnectionView, CreateCloudflareConnectionRequest, SetProjectCloudflareZonesRequest, ZoneView,
};
#[allow(unused_imports)] // the handlers are registered in `crate::openapi`
pub use cloudflare::{
    create_connection, delete_connection, list_connections, set_default_zone, set_project_zones,
    sync_connection,
};

use axum::Json;
use axum::Router;
use axum::http::StatusCode;
use axum::middleware;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use thiserror::Error;

use crate::AppState;
use crate::auth::ErrorView;

/// Builds the connections sub-router.
///
/// `resolve_caller` runs outermost so every route sees the signed-in caller;
/// each handler then requires the admin flag itself (`caller.require_admin()?`).
pub fn router(state: AppState) -> Router<AppState> {
    Router::new()
        .route(
            cloudflare::CONNECTIONS_PATH,
            get(cloudflare::list_connections).post(cloudflare::create_connection),
        )
        .route(
            cloudflare::CONNECTION_PATH,
            delete(cloudflare::delete_connection),
        )
        .route(cloudflare::SYNC_PATH, post(cloudflare::sync_connection))
        .route(
            cloudflare::ZONE_DEFAULT_PATH,
            put(cloudflare::set_default_zone),
        )
        .route(
            cloudflare::PROJECT_ZONES_PATH,
            put(cloudflare::set_project_zones),
        )
        .route(
            tailscale::CONNECTIONS_PATH,
            get(tailscale::list_connections).post(tailscale::create_connection),
        )
        .route(
            tailscale::CONNECTION_PATH,
            delete(tailscale::delete_connection),
        )
        .layer(middleware::from_fn_with_state(
            state,
            crate::auth::resolve_caller,
        ))
}

/// The generic internal-error body, as [`crate::auth::ErrorView`] carries it.
const INTERNAL: &str = "an internal error stopped the request; the server log has the detail";

/// What a connection route answers when it refuses.
#[derive(Debug, Error)]
pub(crate) enum ConnectionError {
    /// Cloudflare would not accept the token. The Cloudflare detail is
    /// logged, never returned (and the token is redacted from it anyway).
    #[error(
        "Cloudflare rejected the token; \
         use a token scoped to Cloudflare Tunnel and DNS edit"
    )]
    TokenRejected,
    /// Cloudflare did not give a usable answer: an upstream 5xx, a transport
    /// failure or an undecodable body (#562). Not a verdict on the token, so
    /// an outage never blames it; the detail is logged, never returned.
    #[error("Cloudflare upstream unavailable; try again later")]
    CloudflareUnavailable,
    /// Tailscale would not accept the OAuth client. The Tailscale detail is
    /// logged, never returned (and the secret is redacted from it anyway).
    #[error(
        "Tailscale rejected the OAuth client; \
         the client needs the devices and auth_keys scopes"
    )]
    ClientRejected,
    /// Tailscale did not give a usable answer: an upstream 5xx, a transport
    /// failure or an undecodable body (#564). Not a verdict on the OAuth
    /// client, so an outage never blames it; the detail is logged, never
    /// returned.
    #[error("Tailscale upstream unavailable; try again later")]
    TailscaleUnavailable,
    /// The token works, but the account has no zones for it.
    #[error("the token sees no zones in this account")]
    NoZones,
    /// No connection with this id.
    #[error("no connection has this id")]
    ConnectionNotFound,
    /// No zone with this id.
    #[error("no zone has this id")]
    ZoneNotFound,
    /// No project that is not being deleted with this id.
    #[error("no active project has this id")]
    ProjectNotFound,
    /// No master key file, so tokens cannot be encrypted (NFR-02).
    #[error("the secrets store is not configured; set NEPHOS_MASTER_KEY_FILE")]
    NoSecrets,
    /// Sign-in or role refusal, answered exactly as the auth routes answer it.
    #[error(transparent)]
    Auth(#[from] crate::auth::Error),
    /// The store refused; only a conflict message is safe to return as-is.
    #[error(transparent)]
    Store(#[from] nephos_store::Error),
    /// The Tailscale store refused; only a conflict message is safe to
    /// return as-is.
    #[error(transparent)]
    TailscaleStore(#[from] nephos_store::tailscale::Error),
    /// A query failed; the detail is logged, never returned.
    #[error(transparent)]
    Sql(#[from] sqlx::Error),
}

/// Maps a Cloudflare client failure to the route error (#562): only Cloudflare's
/// own 401/403 is a genuine token rejection. Everything else the client reports
/// — an upstream 5xx, a transport failure, an undecodable body — is
/// `CloudflareUnavailable` (503, retryable), so an outage or a network failure
/// never blames the caller's token. `Config` is a Nephos-side setup failure
/// (an empty or unusable token, a bad base URL): the request never reached a
/// Cloudflare verdict, so it stays a client error (400) with the detail logged
/// at the call site. Decode is treated as upstream-unavailable rather than a
/// second 502 variant: an unusable answer is as good as none, and retryable.
impl From<cf_client::Error> for ConnectionError {
    fn from(error: cf_client::Error) -> Self {
        match error {
            cf_client::Error::Api {
                status: 401 | 403, ..
            }
            | cf_client::Error::Config(_) => Self::TokenRejected,
            cf_client::Error::Api { .. }
            | cf_client::Error::Transport(_)
            | cf_client::Error::Decode(_) => Self::CloudflareUnavailable,
        }
    }
}

/// Maps a Tailscale client failure to the route error (#564), mirroring the
/// Cloudflare mapping above: only Tailscale's own 401/403 is a genuine
/// rejection of the OAuth client. Everything else the client reports — an
/// upstream 5xx, a transport failure, an undecodable body — is
/// `TailscaleUnavailable` (503, retryable), so an outage or a network failure
/// never blames the caller's client. Decode is treated as upstream-unavailable
/// rather than a second variant: an unusable answer is as good as none, and
/// retryable. `Config` is a Nephos-side setup failure: the request never
/// reached a Tailscale verdict, so it stays a client error (400) with the
/// detail logged at the call site. The production-reachable cases come from
/// the caller (an empty or `.`/`..` tailnet in the request body); a
/// misconfigured `NEPHOS_TAILSCALE_API_BASE` (test/deploy-only; production
/// uses the built-in default) also answers 400 rather than 503, since
/// retrying will not fix it — the same tradeoff as #562 for Cloudflare.
impl From<ts_client::Error> for ConnectionError {
    fn from(error: ts_client::Error) -> Self {
        match error {
            ts_client::Error::Api {
                status: 401 | 403, ..
            }
            | ts_client::Error::Config(_) => Self::ClientRejected,
            ts_client::Error::Api { .. }
            | ts_client::Error::Transport(_)
            | ts_client::Error::Decode(_) => Self::TailscaleUnavailable,
        }
    }
}

impl IntoResponse for ConnectionError {
    fn into_response(self) -> Response {
        match self {
            Self::Auth(error) => error.into_response(),
            Self::Store(nephos_store::Error::Conflict(message)) => {
                (StatusCode::CONFLICT, Json(ErrorView { error: message })).into_response()
            }
            Self::Store(error) => {
                tracing::error!(detail = %error, "cloudflare connection request failed");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(ErrorView {
                        error: INTERNAL.to_owned(),
                    }),
                )
                    .into_response()
            }
            Self::TailscaleStore(nephos_store::tailscale::Error::Conflict(message)) => (
                StatusCode::CONFLICT,
                Json(ErrorView {
                    error: message.to_owned(),
                }),
            )
                .into_response(),
            Self::TailscaleStore(error) => {
                tracing::error!(detail = %error, "tailscale connection request failed");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(ErrorView {
                        error: INTERNAL.to_owned(),
                    }),
                )
                    .into_response()
            }
            Self::Sql(error) => {
                tracing::error!(detail = %error, "cloudflare connection request failed");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(ErrorView {
                        error: INTERNAL.to_owned(),
                    }),
                )
                    .into_response()
            }
            Self::TokenRejected | Self::NoZones | Self::ClientRejected => (
                StatusCode::BAD_REQUEST,
                Json(ErrorView {
                    error: self.to_string(),
                }),
            )
                .into_response(),
            Self::ConnectionNotFound | Self::ZoneNotFound | Self::ProjectNotFound => (
                StatusCode::NOT_FOUND,
                Json(ErrorView {
                    error: self.to_string(),
                }),
            )
                .into_response(),
            Self::NoSecrets | Self::CloudflareUnavailable | Self::TailscaleUnavailable => (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(ErrorView {
                    error: self.to_string(),
                }),
            )
                .into_response(),
        }
    }
}
