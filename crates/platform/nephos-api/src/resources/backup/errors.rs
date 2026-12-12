//! The backup routes' error type and its sanitized HTTP mapping: a provider
//! or Proxmox failure is logged with its detail and answered with a clean
//! message, never the other way round.

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};

use crate::auth::{Error, ErrorView};

/// Why a backup route refused; Proxmox's own text is logged, not returned.
#[derive(Debug, thiserror::Error)]
pub enum BackupError {
    /// The caller check failed (no session, not a member, ...).
    #[error(transparent)]
    Auth(#[from] Error),
    /// A database read or write failed. The detail is logged, never returned.
    #[error(transparent)]
    Sql(#[from] sqlx::Error),
    /// The Virtual Machine is gone from Proxmox or was never in this
    /// project's pool (the guard refused it).
    #[error("no such Virtual Machine in a project you belong to")]
    Gone,
    /// The request breaks a rule; the reason and hint are shown (UX-03).
    #[error("{reason}; {hint}")]
    Invalid {
        /// What is wrong, in user words.
        reason: &'static str,
        /// What to do next.
        hint: &'static str,
    },
    /// The request clashes with the current state (HTTP 409).
    #[error("{0}")]
    Conflict(&'static str),
    /// Proxmox could not be reached at all.
    #[error("Proxmox could not be reached; try again in a moment")]
    Unreachable,
    /// Proxmox refused or failed the backup operation.
    #[error("the backup operation failed on Proxmox; try again in a moment")]
    Proxmox,
    /// The Proxmox task is still running; it may finish shortly.
    #[error("the backup task is still running; check the backups again in a moment")]
    Timeout,
    /// No Proxmox connection is configured for this install.
    #[error("backup operations are not set up")]
    Unavailable,
}

impl IntoResponse for BackupError {
    fn into_response(self) -> Response {
        match self {
            Self::Auth(error) => error.into_response(),
            Self::Sql(error) => {
                // The only place the detail is used: the log.
                tracing::error!(detail = %error, "backup request failed");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(ErrorView {
                        error: "an internal error stopped the request; the server log has the \
                                detail"
                            .to_owned(),
                    }),
                )
                    .into_response()
            }
            Self::Gone => (
                StatusCode::NOT_FOUND,
                Json(ErrorView {
                    error: "no such Virtual Machine in a project you belong to".to_owned(),
                }),
            )
                .into_response(),
            Self::Conflict(message) => (
                StatusCode::CONFLICT,
                Json(ErrorView {
                    error: message.to_owned(),
                }),
            )
                .into_response(),
            Self::Invalid { reason, hint } => (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(ErrorView {
                    error: format!("{reason}; {hint}"),
                }),
            )
                .into_response(),
            Self::Unreachable => (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(ErrorView {
                    error: "Proxmox could not be reached; try again in a moment".to_owned(),
                }),
            )
                .into_response(),
            Self::Unavailable => (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(ErrorView {
                    error: "backup operations are not set up".to_owned(),
                }),
            )
                .into_response(),
            Self::Proxmox => (
                StatusCode::BAD_GATEWAY,
                Json(ErrorView {
                    error: "the backup operation failed on Proxmox; try again in a moment"
                        .to_owned(),
                }),
            )
                .into_response(),
            Self::Timeout => (
                StatusCode::GATEWAY_TIMEOUT,
                Json(ErrorView {
                    error: "the backup task is still running; check the backups again in a \
                            moment"
                        .to_owned(),
                }),
            )
                .into_response(),
        }
    }
}

/// Maps a provider failure to a sanitized HTTP error: the detail is logged,
/// never returned.
pub(crate) fn provider_error(error: nephos_prov_vm::Error) -> BackupError {
    match error {
        nephos_prov_vm::Error::Pve(pve) => pve_error(pve),
        other => {
            tracing::warn!(error = %other, "the backup provider failed");
            BackupError::Proxmox
        }
    }
}

/// Maps a pve-client failure: guard refusals and missing VMs are `404`
/// (ACC-01), an unreachable Proxmox `503`, a task still running `504`, a
/// busy VM `409`, everything else a sanitized `502`.
pub(crate) fn pve_error(error: pve_client::Error) -> BackupError {
    tracing::warn!(error = %error, "Proxmox refused or failed a backup operation");
    if matches!(error, pve_client::Error::Guard(_)) || error.is_not_found() {
        return BackupError::Gone;
    }
    match error {
        pve_client::Error::Transport(_) => BackupError::Unreachable,
        pve_client::Error::TaskTimeout { .. } => BackupError::Timeout,
        pve_client::Error::Locked { .. } => {
            BackupError::Conflict("the Virtual Machine is busy; try again in a moment")
        }
        _ => BackupError::Proxmox,
    }
}

/// Maps a VMID allocation failure: the numbers are contended `409`, a
/// database failure is the sanitized `500`, anything else is logged and a
/// sanitized `502`.
pub(crate) fn vmid_error(error: nephos_ipam::Error) -> BackupError {
    match error {
        nephos_ipam::Error::Contended(_) => {
            BackupError::Conflict("the Virtual Machine ids are busy; try again in a moment")
        }
        nephos_ipam::Error::Sql(sql) => sql.into(),
        other => {
            tracing::warn!(error = %other, "no VMID could be allocated for the restore");
            BackupError::Proxmox
        }
    }
}
