//! What the auth routes answer when something is wrong.
//!
//! Every variant that reaches a client says what to do about it (UX-03).
//! Internal failures are logged with their detail and answered with a generic
//! message, because a SQL error string must never become an HTTP body
//! (no secrets or row values in responses).

use axum::Json;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use nephos_store::users;
use serde::Serialize;
use thiserror::Error;
use utoipa::ToSchema;

/// An auth failure, with the status code and message it answers with.
#[derive(Debug, Error)]
pub enum Error {
    /// No session cookie, or one that does not name a live session.
    #[error("sign in to use this API")]
    Unauthorized,
    /// Signed in, but not allowed to do this.
    #[error("only an administrator can do this")]
    Forbidden,
    /// AUTH-05/AUTH-06 (#596): an enrolled owner must mint a personal API
    /// token from a session that proved the authenticator. The message
    /// states the requirement; it never reveals whether or why the owner
    /// is enrolled.
    #[error("this action needs an authenticator-verified session")]
    TotpProofRequired,
    /// The username or the password is wrong; deliberately says neither.
    #[error("the username or password is wrong")]
    InvalidCredentials,
    /// The account exists but is disabled. Only answered once the password
    /// checked out, so it does not tell strangers which accounts exist.
    #[error("this account is disabled; ask an administrator to enable it")]
    AccountDisabled,
    /// The request is well-formed but cannot be processed (validation failure).
    #[error("{0}")]
    Unprocessable(String),
    /// The username breaks the rule of AUTH-07.
    #[error(
        "a username is 2-32 characters: a lower-case letter, then lower-case \
         letters, digits, dot, underscore or dash"
    )]
    InvalidUsername,
    /// The new password is shorter than the policy allows.
    #[error("the password must be {min} to {max} characters")]
    WeakPassword {
        /// The shortest accepted password.
        min: usize,
        /// The longest accepted password.
        max: usize,
    },
    /// Too many failed sign-ins for this username and address.
    #[error("too many sign-in attempts; wait {retry_after} seconds and try again")]
    TooManyAttempts {
        /// How long the caller must wait, in seconds.
        retry_after: u64,
    },
    /// AUTH-04: the platform must keep one admin login.
    #[error(
        "the last enabled admin cannot be disabled or demoted; \
         make another user an admin first"
    )]
    LastAdmin,
    /// The username is already taken.
    #[error("the username {0:?} is already taken")]
    UsernameTaken(String),
    /// The request conflicts with the current state (for example a name is
    /// already taken).
    #[error("{0}")]
    Conflict(&'static str),
    /// No user has this id.
    #[error("no user has this id")]
    NotFound,
    /// The request body cannot be used as it is.
    #[error("{0}")]
    BadRequest(&'static str),
    /// A dependency failed. The detail is logged, never returned.
    #[error("internal error: {0}")]
    Internal(String),
}

impl Error {
    /// The status code this error answers with.
    pub const fn status(&self) -> StatusCode {
        match self {
            Self::Unauthorized | Self::InvalidCredentials => StatusCode::UNAUTHORIZED,
            Self::Forbidden | Self::AccountDisabled | Self::TotpProofRequired => {
                StatusCode::FORBIDDEN
            }
            Self::TooManyAttempts { .. } => StatusCode::TOO_MANY_REQUESTS,
            Self::LastAdmin | Self::UsernameTaken(_) | Self::Conflict(_) => StatusCode::CONFLICT,
            Self::Unprocessable(_) => StatusCode::UNPROCESSABLE_ENTITY,
            Self::NotFound => StatusCode::NOT_FOUND,
            Self::BadRequest(_) => StatusCode::BAD_REQUEST,
            Self::InvalidUsername | Self::WeakPassword { .. } => StatusCode::UNPROCESSABLE_ENTITY,
            Self::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    /// The message a client sees: what to do, never an internal detail.
    pub fn public_message(&self) -> String {
        match self {
            Self::Internal(_) => {
                "an internal error stopped the request; the server log has the detail".to_owned()
            }
            other => other.to_string(),
        }
    }
}

/// The JSON body of an error answer; every failing route returns this shape.
#[derive(Debug, Serialize, ToSchema)]
pub struct ErrorView {
    /// What went wrong and what to do about it.
    pub error: String,
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        if let Self::Internal(detail) = &self {
            // The only place the detail is used: the log.
            tracing::error!(detail = %detail, "auth request failed");
        }
        let status = self.status();
        let message = self.public_message();
        let mut response = (status, Json(ErrorView { error: message })).into_response();
        if let Self::TooManyAttempts { retry_after } = &self
            && let Ok(value) = HeaderValue::from_str(&retry_after.to_string())
        {
            response.headers_mut().insert(header::RETRY_AFTER, value);
        }
        response
    }
}

impl From<users::Error> for Error {
    fn from(error: users::Error) -> Self {
        match error {
            users::Error::UsernameTaken(username) => Self::UsernameTaken(username),
            users::Error::NotFound(_) => Self::NotFound,
            users::Error::LastAdmin => Self::LastAdmin,
            other => Self::Internal(other.to_string()),
        }
    }
}

impl From<sqlx::Error> for Error {
    fn from(error: sqlx::Error) -> Self {
        Self::Internal(error.to_string())
    }
}

impl From<nephos_store::identity_providers::Error> for Error {
    fn from(error: nephos_store::identity_providers::Error) -> Self {
        match error {
            nephos_store::identity_providers::Error::NotFound(_) => Self::NotFound,
            nephos_store::identity_providers::Error::ProviderInUse(_) => {
                Self::Conflict("the provider is still in use by linked accounts")
            }
            nephos_store::identity_providers::Error::IdentityExists => {
                Self::Conflict("the identity link already exists")
            }
            other => Self::Internal(other.to_string()),
        }
    }
}

impl From<nephos_store::shapes::Error> for Error {
    fn from(error: nephos_store::shapes::Error) -> Self {
        match error {
            nephos_store::shapes::Error::SeriesNotFound(_) => Self::NotFound,
            nephos_store::shapes::Error::ShapeNotFound(_) => Self::NotFound,
            nephos_store::shapes::Error::SeriesCodeTaken(_) => {
                Self::Conflict("series code already exists")
            }
            nephos_store::shapes::Error::ShapeSizeTaken(_, _) => {
                Self::Conflict("shape size already exists in series")
            }
            nephos_store::shapes::Error::SeriesHasShapes(_) => {
                Self::Conflict("series has shapes; delete them first")
            }
            nephos_store::shapes::Error::ShapeInUse(_) => {
                Self::Conflict("shape is used by VMs; cannot delete")
            }
            nephos_store::shapes::Error::InvalidSeriesCode(_) => {
                Self::BadRequest("series code must be a lower-case letter followed by digits")
            }
            nephos_store::shapes::Error::InvalidShapeSize(_) => {
                Self::BadRequest("shape size must be lower-case alphanumeric")
            }
            nephos_store::shapes::Error::DefaultShapeAlreadySet => {
                Self::Conflict("a default shape already exists")
            }
            nephos_store::shapes::Error::DefaultShapeRequired => {
                Self::BadRequest("exactly one default shape is required")
            }
            nephos_store::shapes::Error::FlexCannotBeDefault => {
                Self::BadRequest("the flex shape cannot be the default")
            }
            nephos_store::shapes::Error::FlexMustBeEmpty => {
                Self::BadRequest("flex shape must have no vCPU or memory")
            }
            nephos_store::shapes::Error::NonFlexMustHaveSize => {
                Self::BadRequest("non-flex shape must have vCPU and memory")
            }
            nephos_store::shapes::Error::VcpuPositive => Self::BadRequest("vcpu must be positive"),
            nephos_store::shapes::Error::MemoryPositive => {
                Self::BadRequest("memory_mib must be positive")
            }
            nephos_store::shapes::Error::Sql(e) => Self::Internal(e.to_string()),
        }
    }
}

impl From<nephos_engine::project::Error> for Error {
    fn from(error: nephos_engine::project::Error) -> Self {
        match error {
            nephos_engine::project::Error::Sql(e) => Self::Internal(e.to_string()),
            nephos_engine::project::Error::Project(e) => e.into(),
            nephos_engine::project::Error::Queue(e) => Self::Internal(e.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statuses_match_the_failure() {
        assert_eq!(Error::Unauthorized.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(Error::InvalidCredentials.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(Error::Forbidden.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            Error::TooManyAttempts { retry_after: 1 }.status(),
            StatusCode::TOO_MANY_REQUESTS
        );
        assert_eq!(Error::LastAdmin.status(), StatusCode::CONFLICT);
        assert_eq!(
            Error::InvalidUsername.status(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(
            Error::Internal("x".to_owned()).status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
        assert_eq!(
            Error::Conflict("the provider is still in use").status(),
            StatusCode::CONFLICT
        );
    }

    #[test]
    fn an_internal_error_never_echoes_its_detail() {
        let message =
            Error::Internal("relation \"users\" does not exist".to_owned()).public_message();
        assert!(!message.contains("users"), "{message}");
        assert!(message.contains("server log"), "{message}");
    }
}
