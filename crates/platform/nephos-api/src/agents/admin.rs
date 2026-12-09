//! Admin routes for host agents: list hosts, create enrolment tokens.

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::Serialize;
use time::{Duration, OffsetDateTime};
use utoipa::ToSchema;
use uuid::Uuid;

use super::token_hash;
use crate::AppState;
use crate::auth::{Caller, Error};

/// Path of `GET /api/admin/hosts`.
pub const HOSTS_PATH: &str = "/api/admin/hosts";
/// Path of `POST /api/admin/agent-tokens`.
pub const TOKENS_PATH: &str = "/api/admin/agent-tokens";

/// The number of random bytes in an enrolment token (256 bits).
const TOKEN_BYTES: usize = 32;
/// An enrolment token expires 15 minutes after creation (ARC-08).
const TOKEN_TTL: Duration = Duration::minutes(15);

/// A host with its agent status, as the admin API returns it.
///
/// The certificate fingerprint itself is never returned: only whether the
/// host has enrolled.
#[derive(Debug, Serialize, ToSchema, sqlx::FromRow)]
pub struct HostAgentView {
    /// Permanent id (UUIDv7, AD-09).
    pub id: Uuid,
    /// Host name.
    pub name: String,
    /// The Proxmox node the host runs on.
    pub pve_node: String,
    /// Whether the host has enrolled (`agent_cert_fingerprint` is not null).
    pub enrolled: bool,
    /// The config version the panel last wrote for this host.
    pub config_version: i64,
    /// The version the host last reported as applied.
    pub applied_version: i64,
    /// The host's VRRP state, if any.
    pub vrrp_state: Option<String>,
    /// When the agent last contacted the panel (UTC), if ever.
    #[serde(with = "time::serde::rfc3339::option")]
    pub agent_seen_at: Option<OffsetDateTime>,
}

/// The plaintext enrolment token and when it expires.
///
/// The plaintext is returned only in this response: the row stores only its
/// SHA-256, and the token is never logged.
#[derive(Debug, Serialize, ToSchema)]
pub struct AgentTokenView {
    /// The plaintext token: 32 random bytes, base64url without padding (43 chars).
    /// Show it to the administrator once; `nephos-node join <token>` redeems it.
    pub token: String,
    /// When the token expires (UTC), 15 minutes after creation (ARC-08).
    #[serde(with = "time::serde::rfc3339")]
    pub expires_at: OffsetDateTime,
}

/// `GET /api/admin/hosts` — every host with its agent status (administrators).
#[utoipa::path(
    get,
    path = "/api/admin/hosts",
    tag = "admin",
    operation_id = "admin_list_hosts",
    responses(
        (status = 200, description = "The hosts with their agent status", body = Vec<HostAgentView>),
        (status = 401, description = "Not signed in", body = crate::auth::ErrorView),
        (status = 403, description = "Only administrators may list hosts", body = crate::auth::ErrorView),
    )
)]
pub async fn list_hosts(
    State(state): State<AppState>,
    caller: Caller,
) -> Result<Json<Vec<HostAgentView>>, Error> {
    caller.require_admin()?;
    let pool = state.db().pool();
    let rows: Vec<HostAgentView> = sqlx::query_as(
        "select id, name, pve_node, agent_cert_fingerprint is not null as enrolled, \
         config_version, applied_version, vrrp_state, agent_seen_at \
         from hosts \
         order by name",
    )
    .fetch_all(pool)
    .await?;
    Ok(Json(rows))
}

/// `POST /api/admin/agent-tokens` — create a one-time enrolment token
/// (administrators). The plaintext is returned once and never stored.
#[utoipa::path(
    post,
    path = "/api/admin/agent-tokens",
    tag = "admin",
    responses(
        (status = 201, description = "The enrolment token, shown once", body = AgentTokenView),
        (status = 401, description = "Not signed in", body = crate::auth::ErrorView),
        (status = 403, description = "Only administrators may create tokens", body = crate::auth::ErrorView),
    )
)]
pub async fn create_token(
    State(state): State<AppState>,
    caller: Caller,
) -> Result<(StatusCode, Json<AgentTokenView>), Error> {
    caller.require_admin()?;
    let pool = state.db().pool();
    let mut bytes = [0u8; TOKEN_BYTES];
    rand::fill(&mut bytes[..]);
    let token = URL_SAFE_NO_PAD.encode(bytes);
    let expires_at = OffsetDateTime::now_utc() + TOKEN_TTL;
    sqlx::query(
        "insert into agent_enrolment_tokens (token_hash, created_by, expires_at) \
         values ($1, $2, $3)",
    )
    .bind(token_hash(&token))
    .bind(caller.id())
    .bind(expires_at)
    .execute(pool)
    .await?;
    Ok((
        StatusCode::CREATED,
        Json(AgentTokenView { token, expires_at }),
    ))
}

#[cfg(test)]
#[path = "admin_tests.rs"]
mod tests;
