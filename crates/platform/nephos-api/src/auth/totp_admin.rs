//! Administrator reset of another local account's TOTP factor (#598).
//!
//! `POST /api/admin/users/{id}/totp/reset` takes NO body and needs a live
//! admin browser session: the [`Caller`] extractor answers `401` without a
//! signed-in caller, [`BrowserSession`] answers `403` for a bearer-only
//! request, and [`Caller::require_admin`] answers `403` for a non-admin.
//! Self-reset is `403` too — the store refuses it before anything else.
//!
//! The whole decision belongs to the store's
//! [`users::totp::reset_totp`](nephos_store::users::totp::reset_totp):
//! UUID-ordered actor/target locks, the write-time recheck of the actor's
//! live session and admin status, the credential cleanup and the single
//! `auth.totp.reset` audit row all happen there, in one transaction (NFR-02:
//! ids and action only, never credential material). This module maps the
//! outcome to the documented status and nothing else:
//!
//! | store outcome            | status |
//! |--------------------------|--------|
//! | `Reset` (state changed)  | `204`  |
//! | `NoOp` (already off)     | `204`, no second audit, no revocation |
//! | `Missing` (no such user) | `404`  |
//! | `Conflict` (OIDC-only)   | `409`  |
//! | `Forbidden` (self, or the write-time recheck failed) | `403` |
//!
//! Password reset alone keeps the factor (#589); this route never touches
//! the password. Sole-admin device loss is a separate operator break-glass
//! follow-up.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use nephos_store::users::totp::{ResetOutcome, reset_totp as store_reset_totp};
use uuid::Uuid;

use super::error::ErrorView;
use super::tokens::BrowserSession;
use super::{Caller, Error};
use crate::AppState;

/// Path of `POST /api/admin/users/{id}/totp/reset`.
pub const USER_TOTP_RESET_PATH: &str = "/api/admin/users/{id}/totp/reset";

/// `POST /api/admin/users/{id}/totp/reset` — clear another local account's
/// TOTP factor and pending enrolment.
///
/// A live admin browser session is the only credential that works; the
/// target must be a different local account. `204` covers both the reset
/// and the already-off no-op; the retry of a completed reset audits and
/// revokes nothing again.
#[utoipa::path(
    post,
    path = "/api/admin/users/{id}/totp/reset",
    tag = "admin",
    params(("id" = Uuid, Path, description = "The user's id")),
    responses(
        (status = 204, description = "The factor and pending enrolment are cleared and the target's sessions and tokens ended; already off answers the same, without a second audit or revocation"),
        (status = 401, description = "Not signed in", body = ErrorView),
        (status = 403, description = "Not an administrator, a bearer token, or a self-reset", body = ErrorView),
        (status = 404, description = "No user has this id", body = ErrorView),
        (status = 409, description = "The target is an OIDC-only account with no local factor", body = ErrorView)
    )
)]
pub async fn reset_totp(
    State(state): State<AppState>,
    caller: Caller,
    session: BrowserSession,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, Error> {
    caller.require_admin()?;
    let outcome = store_reset_totp(state.db().pool(), caller.id(), &session.token_hash, id)
        .await
        .map_err(|error| Error::Internal(error.to_string()))?;
    Ok(match outcome {
        ResetOutcome::Reset | ResetOutcome::NoOp => StatusCode::NO_CONTENT,
        ResetOutcome::Missing => return Err(Error::NotFound),
        ResetOutcome::Conflict => {
            return Err(Error::Conflict(
                "an OIDC-only account has no local factor to reset",
            ));
        }
        ResetOutcome::Forbidden => return Err(Error::Forbidden),
    })
}

#[cfg(test)]
mod tests;
