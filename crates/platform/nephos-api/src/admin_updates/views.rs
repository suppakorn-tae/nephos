//! JSON views and error mapping of the administrator updates API.

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use nephos_engine::update_run;
use nephos_store::updates::{Release, UpdateRun};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use time::OffsetDateTime;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::auth::{Error as AuthError, ErrorView};

/// The running versions and the newest verified release.
#[derive(Debug, Serialize, ToSchema)]
pub struct UpdatesOverview {
    /// The version of the running panel.
    pub panel_version: String,
    /// Every host with the agent version it last reported, ordered by name.
    pub agents: Vec<AgentVersionView>,
    /// The newest release whose signature and checksum were verified, if any.
    pub latest_release: Option<ReleaseView>,
    /// The update run that has not finished, if any.
    pub active_run: Option<UpdateRunView>,
}

/// One host and the agent version it last reported.
#[derive(Debug, Serialize, sqlx::FromRow, ToSchema)]
pub struct AgentVersionView {
    /// The host's permanent id.
    pub host_id: Uuid,
    /// The host name.
    pub name: String,
    /// The agent version the host last reported, if any.
    pub agent_version: Option<String>,
    /// When the agent last contacted the panel (UTC), if ever.
    #[serde(with = "time::serde::rfc3339::option")]
    pub agent_seen_at: Option<OffsetDateTime>,
}

/// A verified release.
#[derive(Debug, Serialize, ToSchema)]
pub struct ReleaseView {
    /// The release version.
    pub version: String,
    /// The release notes.
    pub notes: String,
    /// When the release was published (UTC).
    #[serde(with = "time::serde::rfc3339")]
    pub published_at: OffsetDateTime,
}

impl From<Release> for ReleaseView {
    fn from(release: Release) -> Self {
        Self {
            version: release.version,
            notes: release.notes,
            published_at: release.published_at,
        }
    }
}

/// The answer of a release check.
#[derive(Debug, Serialize, ToSchema)]
pub struct CheckView {
    /// The newest verified release, or null when there is none.
    pub latest_release: Option<ReleaseView>,
}

/// The progress of one update run, as stored.
#[derive(Debug, Serialize, ToSchema)]
pub struct UpdateRunView {
    /// The run id.
    pub id: Uuid,
    /// The version the run updates to.
    pub target_version: String,
    /// `preflight`, `agents`, `stopped`, `panel`, `gateways`, `done` or `failed`.
    pub state: String,
    /// Progress of each step as stored, with `error` when the run stopped.
    #[schema(value_type = Object)]
    pub steps: Value,
    /// The administrator who started the run.
    pub started_by: Uuid,
    /// When the run started (UTC).
    #[serde(with = "time::serde::rfc3339")]
    pub started_at: OffsetDateTime,
    /// When the run last changed (UTC).
    #[serde(with = "time::serde::rfc3339")]
    pub updated_at: OffsetDateTime,
    /// When the run finished (UTC); null while it is unfinished.
    #[serde(with = "time::serde::rfc3339::option")]
    pub finished_at: Option<OffsetDateTime>,
}

impl From<UpdateRun> for UpdateRunView {
    fn from(run: UpdateRun) -> Self {
        Self {
            id: run.id,
            target_version: run.target_version,
            state: run.state,
            steps: run.steps,
            started_by: run.started_by,
            started_at: run.started_at,
            updated_at: run.updated_at,
            finished_at: run.finished_at,
        }
    }
}

/// The version to update to. It must be a verified release.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct StartRunRequest {
    /// The release version, as listed by the overview.
    pub target_version: String,
}

/// Why an updates route refused or failed.
#[derive(Debug, thiserror::Error)]
pub(crate) enum UpdatesError {
    #[error(transparent)]
    Auth(#[from] AuthError),
    #[error(transparent)]
    Sql(#[from] sqlx::Error),
    #[error(transparent)]
    Store(#[from] nephos_store::Error),
    #[error(transparent)]
    Engine(#[from] update_run::Error),
    #[error("could not check for a new release; the panel log has the detail")]
    Feed,
    #[error("no update run has this id")]
    NotFound,
    #[error("no update run is in progress")]
    NoActiveRun,
    #[error("{0}")]
    Conflict(&'static str),
}

impl IntoResponse for UpdatesError {
    fn into_response(self) -> Response {
        // Auth errors answer for themselves. A database or store failure is
        // logged and answered with the generic message, never its detail.
        let status = match &self {
            Self::Auth(_) | Self::Sql(_) | Self::Store(_) => {
                return self.into_auth().into_response();
            }
            Self::Feed => StatusCode::BAD_GATEWAY,
            Self::NotFound | Self::NoActiveRun => StatusCode::NOT_FOUND,
            Self::Conflict(_) => StatusCode::CONFLICT,
            Self::Engine(
                update_run::Error::InProgress(_) | update_run::Error::WrongState { .. },
            ) => StatusCode::CONFLICT,
            Self::Engine(update_run::Error::UnknownRelease(_)) => StatusCode::UNPROCESSABLE_ENTITY,
            Self::Engine(update_run::Error::Missing(_)) => StatusCode::NOT_FOUND,
            Self::Engine(_) => return self.into_auth().into_response(),
        };
        let body = ErrorView {
            error: self.to_string(),
        };
        (status, Json(body)).into_response()
    }
}

impl UpdatesError {
    fn into_auth(self) -> AuthError {
        match self {
            Self::Auth(error) => error,
            other => AuthError::Internal(other.to_string()),
        }
    }
}
