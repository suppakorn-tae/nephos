//! Admin routes for host agents: list hosts, create enrolment tokens.

use axum::Json;
use axum::extract::{Path, State};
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
/// Path of `POST /api/admin/hosts/{id}/agent-reset`.
pub const RESET_PATH: &str = "/api/admin/hosts/{id}/agent-reset";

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
    /// The agent version the host last reported, if any.
    pub agent_version: Option<String>,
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
         config_version, applied_version, vrrp_state, agent_seen_at, agent_version \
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

/// `POST /api/admin/hosts/{id}/agent-reset` — reset a host's agent identity
/// (administrators). Clears the certificate fingerprint and drops any enrolment
/// token, so the host can enrol again. Idempotent: resetting an already-reset
/// host is still `204`; resetting an unknown host is `404`.
#[utoipa::path(
    post,
    path = "/api/admin/hosts/{id}/agent-reset",
    tag = "admin",
    params(
        ("id" = Uuid, Path, description = "The host whose agent identity to reset")
    ),
    responses(
        (status = 204, description = "The host's agent identity was reset"),
        (status = 401, description = "Not signed in", body = crate::auth::ErrorView),
        (status = 403, description = "Only administrators may reset hosts", body = crate::auth::ErrorView),
        (status = 404, description = "No host with this id", body = crate::auth::ErrorView),
    )
)]
pub async fn reset_host(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, Error> {
    caller.require_admin()?;
    let pool = state.db().pool();
    let mut tx = pool.begin().await?;
    // `id` is the primary key, so 0 rows affected means no such host: 404. An
    // already-reset host still matches (1 row), so a second reset is 204.
    let updated = sqlx::query(
        "update hosts set agent_cert_fingerprint = null, agent_seen_at = null, \
         agent_vpc_firewall = false, agent_addon_snippets = false where id = $1",
    )
    .bind(id)
    .execute(&mut *tx)
    .await?;
    if updated.rows_affected() == 0 {
        return Err(Error::NotFound);
    }
    sqlx::query("delete from agent_enrolment_tokens where host_id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
#[path = "admin_tests.rs"]
mod tests;
