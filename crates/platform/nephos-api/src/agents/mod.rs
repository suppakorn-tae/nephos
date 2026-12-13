//! Agent endpoints: `nephos-node` enrols with a one-time token, pulls its desired config and reports (AD-03).
//!
//! - `POST /api/agent/v1/enrol` redeems an `agent_enrolment_tokens` row and returns the signed
//!   client certificate. It is the only unauthenticated agent route; the token is the credential.
//! - `GET /api/agent/v1/config` returns the host's complete [`DesiredHostConfig`].
//! - `POST /api/agent/v1/report` records the applied version and the host's health.
//! - `GET /api/agent/v1/releases/{version}` downloads a verified agent binary.
//!
//! These three identify the host by the fingerprint of its verified client certificate. The TLS
//! layer that verifies the certificate puts a [`ClientCertFingerprint`] in the request
//! extensions; without it the routes answer `401`, so nothing is reachable by header spoofing.
//! These routes are for agents, not the dashboard, so they are not in the OpenAPI document.

use std::sync::Arc;

use async_trait::async_trait;
use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{FromRequestParts, State};
use axum::http::StatusCode;
use axum::http::request::Parts;
use axum::middleware::from_fn_with_state;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use nephos_core::ResourceId;
use nephos_proto::{
    AgentReport, DesiredHostConfig, EnrolmentRequest, EnrolmentResponse, PROTOCOL_VERSION,
    VPC_FIREWALL_VERSION, VrrpState,
};
use serde_json::json;
use sha2::{Digest as _, Sha256};
use thiserror::Error;
use uuid::Uuid;

use crate::AppState;
use crate::auth::resolve_caller;

/// Path of `POST` enrolment.
pub const ENROL_PATH: &str = "/api/agent/v1/enrol";
/// Path of `GET` desired config.
pub const CONFIG_PATH: &str = "/api/agent/v1/config";
/// Path of `POST` report.
pub const REPORT_PATH: &str = "/api/agent/v1/report";
/// Path of `GET` agent binary downloads.
pub const RELEASE_PATH: &str = "/api/agent/v1/releases/{version}";

/// The fingerprint of the client certificate the TLS layer verified for this request.
///
/// Whatever terminates mutual TLS inserts this into the request extensions after verifying
/// the chain against the panel CA. Nothing else may.
#[derive(Clone, Debug)]
pub struct ClientCertFingerprint(pub String);

/// A certificate issued for an agent's CSR.
#[derive(Clone, Debug)]
pub struct IssuedCertificate {
    /// PEM client certificate.
    pub certificate_pem: String,
    /// PEM bundle the agent must trust for the panel.
    pub ca_certificate_pem: String,
    /// Fingerprint stored as `hosts.agent_cert_fingerprint`.
    pub fingerprint: String,
}

/// The panel CA's signing failed.
#[derive(Debug, Error)]
#[error("certificate authority: {0}")]
pub struct CaError(pub String);

/// Signs agent CSRs. The CA itself is a later issue; the server installs one with
/// [`AppState::with_agent_ca`]. Without one, enrolment answers `503`.
#[async_trait]
pub trait AgentCa: Send + Sync {
    /// Signs `csr_pem` for `hostname`.
    async fn sign(&self, csr_pem: &str, hostname: &str) -> Result<IssuedCertificate, CaError>;
}

/// What an agent route answers when it refuses.
#[derive(Debug, Error)]
enum AgentError {
    #[error("no verified client certificate; enrol this host first")]
    Unauthenticated,
    #[error("the enrolment token is invalid, expired or already used")]
    BadToken,
    #[error("no host with this name and Proxmox node is registered on the panel")]
    UnknownHost,
    #[error("no verified agent release for this version")]
    ReleaseNotFound,
    #[error("this host is already enrolled; ask an administrator to reset it")]
    AlreadyEnrolled,
    #[error("the report is for a different host than the certificate")]
    WrongHost,
    #[error("{0}")]
    BadRequest(String),
    #[error("{0}")]
    Unavailable(&'static str),
    #[error("the panel could not complete this request")]
    Internal(String),
}

impl IntoResponse for AgentError {
    fn into_response(self) -> Response {
        let status = match &self {
            Self::Unauthenticated | Self::BadToken => StatusCode::UNAUTHORIZED,
            Self::UnknownHost | Self::ReleaseNotFound => StatusCode::NOT_FOUND,
            Self::AlreadyEnrolled => StatusCode::CONFLICT,
            Self::WrongHost => StatusCode::FORBIDDEN,
            Self::BadRequest(_) => StatusCode::BAD_REQUEST,
            Self::Unavailable(_) => StatusCode::SERVICE_UNAVAILABLE,
            Self::Internal(detail) => {
                tracing::error!(%detail, "agent request failed");
                StatusCode::INTERNAL_SERVER_ERROR
            }
        };
        (status, Json(json!({ "detail": self.to_string() }))).into_response()
    }
}

impl From<sqlx::Error> for AgentError {
    fn from(error: sqlx::Error) -> Self {
        Self::Internal(error.to_string())
    }
}

/// The host a verified client certificate belongs to.
struct AgentHost(Uuid, String);

impl FromRequestParts<AppState> for AgentHost {
    type Rejection = AgentError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let fingerprint = parts
            .extensions
            .get::<ClientCertFingerprint>()
            .ok_or(AgentError::Unauthenticated)?;
        if fingerprint.0.is_empty() {
            return Err(AgentError::Unauthenticated);
        }
        let id: Option<Uuid> =
            sqlx::query_scalar("select id from hosts where agent_cert_fingerprint = $1")
                .bind(&fingerprint.0)
                .fetch_optional(state.db().pool())
                .await?;
        id.map(|id| Self(id, fingerprint.0.clone()))
            .ok_or(AgentError::Unauthenticated)
    }
}

mod admin;
mod ca;
mod ca_store;
mod firewalls;
pub(crate) mod gateways;
pub mod mtls;
mod release;

pub use admin::{AgentTokenView, HostAgentView, create_token, list_hosts, reset_host};
pub use ca::RcgenCa;
pub use ca_store::load_or_create;

#[allow(unused_imports)] // the utoipa path items, registered in `crate::openapi`
pub use admin::{__path_create_token, __path_list_hosts, __path_reset_host};

/// Builds the agent sub-router.
pub fn router(state: AppState) -> Router<AppState> {
    Router::new()
        .route(ENROL_PATH, post(enrol))
        .route(CONFIG_PATH, get(config))
        .route(REPORT_PATH, post(report))
        .route(RELEASE_PATH, get(release::download))
        .route(admin::HOSTS_PATH, get(admin::list_hosts))
        .route(admin::TOKENS_PATH, post(admin::create_token))
        .route(admin::RESET_PATH, post(admin::reset_host))
        // The admin routes need the signed-in caller (`401` without a session,
        // `403` without the admin flag); the agent routes do not use it.
        .layer(from_fn_with_state(state.clone(), resolve_caller))
}

pub(super) fn token_hash(token: &str) -> Vec<u8> {
    Sha256::digest(token.as_bytes()).to_vec()
}

async fn enrol(State(state): State<AppState>, body: Bytes) -> Result<Response, AgentError> {
    let request: EnrolmentRequest = nephos_proto::decode(&body, PROTOCOL_VERSION)
        .map_err(|rejected| AgentError::BadRequest(rejected.detail))?;
    request
        .validate()
        .map_err(|e| AgentError::BadRequest(e.to_string()))?;
    let ca = state
        .agent_ca()
        .ok_or(AgentError::Unavailable("the panel CA is not configured"))?;
    let agent_url = state.agent_url();
    if agent_url.is_empty() {
        return Err(AgentError::Unavailable("the agent URL is not configured"));
    }
    let agent_url = agent_url.to_owned();

    let mut tx = state.db().pool().begin().await?;
    // The token row is locked, so two agents racing for one token cannot both win.
    let token_id: Option<Uuid> = sqlx::query_scalar(
        "select id from agent_enrolment_tokens \
         where token_hash = $1 and used_at is null and expires_at > now() for update",
    )
    .bind(token_hash(&request.token))
    .fetch_optional(&mut *tx)
    .await?;
    let token_id = token_id.ok_or(AgentError::BadToken)?;
    let host_id: Option<Uuid> =
        sqlx::query_scalar("select id from hosts where name = $1 and pve_node = $2 for update")
            .bind(&request.hostname)
            .bind(&request.pve_node)
            .fetch_optional(&mut *tx)
            .await?;
    let host_id = host_id.ok_or(AgentError::UnknownHost)?;

    let issued = ca
        .sign(&request.certificate_signing_request_pem, &request.hostname)
        .await
        .map_err(|e| AgentError::Internal(e.to_string()))?;
    let response = EnrolmentResponse {
        protocol_version: PROTOCOL_VERSION,
        panel_url: agent_url,
        host_id: Some(ResourceId::from_uuid(host_id)),
        client_certificate_pem: issued.certificate_pem,
        ca_certificate_pem: issued.ca_certificate_pem,
    };
    response
        .validate()
        .map_err(|e| AgentError::Internal(e.to_string()))?;

    sqlx::query("update agent_enrolment_tokens set used_at = now(), host_id = $2 where id = $1")
        .bind(token_id)
        .bind(host_id)
        .execute(&mut *tx)
        .await
        .map_err(already_enrolled)?;
    let updated = sqlx::query(
        "update hosts set agent_cert_fingerprint = $2, agent_seen_at = now() \
         where id = $1 and agent_cert_fingerprint is null",
    )
    .bind(host_id)
    .bind(&issued.fingerprint)
    .execute(&mut *tx)
    .await
    .map_err(already_enrolled)?;
    if updated.rows_affected() == 0 {
        return Err(AgentError::AlreadyEnrolled);
    }
    tx.commit().await?;
    tracing::info!(%host_id, "agent enrolled");
    Ok(Json(response).into_response())
}

/// A unique violation while binding the token or fingerprint means the host was enrolled before.
fn already_enrolled(error: sqlx::Error) -> AgentError {
    match &error {
        sqlx::Error::Database(db) if db.is_unique_violation() => AgentError::AlreadyEnrolled,
        _ => error.into(),
    }
}

async fn config(
    State(state): State<AppState>,
    AgentHost(host_id, fingerprint): AgentHost,
) -> Result<Json<DesiredHostConfig>, AgentError> {
    let pool = state.db().pool();
    sqlx::query("update hosts set agent_seen_at = now() where id = $1")
        .bind(host_id)
        .execute(pool)
        .await?;
    let (version, vpc_firewalls) = firewalls::desired(pool, host_id, &fingerprint).await?;
    // The per-host sections are filled in by the network providers as they land; a host
    // with nothing assigned gets the complete, empty config (empty means "none of these").
    let config = DesiredHostConfig {
        protocol_version: if vpc_firewalls.is_some() {
            VPC_FIREWALL_VERSION
        } else {
            nephos_proto::ProtocolVersion::new(1, 0)
        },
        host_id: ResourceId::from_uuid(host_id),
        version: u64::try_from(version).unwrap_or_default(),
        nat_rules: Vec::new(),
        vrf_routes: Vec::new(),
        keepalived_instances: Vec::new(),
        gateways: gateways::gateways_for_host(&state, host_id).await?,
        arp_probes: Vec::new(),
        vpc_firewalls,
        agent_release: release::for_host(pool, host_id).await?,
    };
    // A config that does not validate must not reach an agent: it keeps its last
    // good config (#199) and the panel answers `500` instead.
    config
        .validate()
        .map_err(|e| AgentError::Internal(e.to_string()))?;
    Ok(Json(config))
}

async fn report(
    State(state): State<AppState>,
    AgentHost(host_id, fingerprint): AgentHost,
    body: Bytes,
) -> Result<StatusCode, AgentError> {
    let report: AgentReport = nephos_proto::decode(&body, PROTOCOL_VERSION)
        .map_err(|rejected| AgentError::BadRequest(rejected.detail))?;
    report
        .check_supported_by(PROTOCOL_VERSION)
        .map_err(|e| AgentError::BadRequest(e.to_string()))?;
    report
        .validate()
        .map_err(|e| AgentError::BadRequest(e.to_string()))?;
    if report.host_id.as_uuid() != host_id {
        return Err(AgentError::WrongHost);
    }
    let agent_version = report.agent_version.trim();
    if agent_version.chars().count() > 64 {
        return Err(AgentError::BadRequest(
            "agent_version is longer than 64 characters".into(),
        ));
    }
    // PostgreSQL text cannot store a NUL character.
    if agent_version.contains('\0') {
        return Err(AgentError::BadRequest(
            "agent_version contains a NUL character".into(),
        ));
    }
    let applied = i64::try_from(report.applied_version)
        .map_err(|_| AgentError::BadRequest("applied_version is out of range".into()))?;
    let vrrp = summarise_vrrp(&report);
    // The first 1.1 configuration needs its own revision so the report for
    // the preceding 1.0 configuration cannot acknowledge it.
    let supports_firewall = !VPC_FIREWALL_VERSION.is_newer_than(report.protocol_version);
    let updated = sqlx::query(
        "update hosts set applied_version = least($2, config_version), \
         vrrp_state = coalesce($3, vrrp_state), agent_version = $4, agent_seen_at = now(),
         config_version = config_version + (not agent_vpc_firewall and $5)::int,
         agent_vpc_firewall = $5
         where id = $1 and agent_cert_fingerprint = $6",
    )
    .bind(host_id)
    .bind(applied)
    .bind(vrrp)
    .bind(agent_version)
    .bind(supports_firewall)
    .bind(fingerprint)
    .execute(state.db().pool())
    .await?;
    if updated.rows_affected() == 0 {
        return Err(AgentError::Unauthenticated);
    }
    Ok(StatusCode::NO_CONTENT)
}

/// One `hosts.vrrp_state` value from the instances: any master wins, then fault, then backup.
fn summarise_vrrp(report: &AgentReport) -> Option<&'static str> {
    let has = |wanted: VrrpState| report.keepalived.iter().any(|k| k.state == wanted);
    if has(VrrpState::Master) {
        Some("MASTER")
    } else if has(VrrpState::Fault) {
        Some("FAULT")
    } else if has(VrrpState::Backup) {
        Some("BACKUP")
    } else {
        None
    }
}

impl AppState {
    /// Installs the CA that signs agent CSRs at enrolment.
    #[must_use]
    pub fn with_agent_ca(mut self, ca: Arc<dyn AgentCa>) -> Self {
        self.agent_ca = Some(ca);
        self
    }

    /// The agent CA, if one is installed.
    pub fn agent_ca(&self) -> Option<&Arc<dyn AgentCa>> {
        self.agent_ca.as_ref()
    }
}

#[cfg(test)]
mod test_support;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod gateways_tests;

#[cfg(test)]
mod ca_tests;

#[cfg(test)]
mod mtls_tests;

#[cfg(test)]
mod release_tests;
