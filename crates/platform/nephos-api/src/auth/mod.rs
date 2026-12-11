//! Local accounts, sign-in and browser sessions (AUTH-01, AUTH-04, AUTH-07,
//! EP-08).
//!
//! This module is the request side of the identity tables in
//! [`nephos_store::users`]:
//!
//! - `POST /api/auth/login` checks a username and an argon2id password,
//!   throttles failures, starts a session and sets the `__Host-nephos`
//!   cookie;
//! - `POST /api/auth/logout` deletes the session and clears the cookie;
//! - `GET /api/auth/me` returns the signed-in user;
//! - `POST /api/auth/password` lets a person change their own password;
//! - `GET|POST /api/admin/users`, `PATCH /api/admin/users/{id}` and
//!   `POST /api/admin/users/{id}/password` are the administrator's user
//!   management (create with a one-time password, disable, reset).
//!
//! # The request identity
//!
//! One middleware runs in front of every route in [`router`]: when the
//! request carries a live session cookie or personal API token it resolves the user and puts a
//! [`Caller`] into the request extensions. A route that needs a caller takes
//! [`Caller`] as an extractor and therefore answers `401` without one;
//! nothing has to remember to check. The same middleware also inserts
//! [`Visibility`](crate::sse::Visibility) for the event stream, so the live
//! feed shows a signed-in person exactly their projects (and every event to
//! an admin).
//!
//! Authorisation by project role (issue #17) lives in [`authz`]: every
//! project handler learns the caller and their role, non-members receive
//! `404`, `Viewer` is read-only, and administrator-only routes use
//! [`ProjectMember::require_owner`](authz::ProjectMember::require_owner).
//! This module answers "who is calling" and "is an administrator".
//!
//! # Security notes
//!
//! - Passwords are never stored, logged or echoed; only argon2id PHC strings
//!   reach the database (see [`password`]).
//! - Sessions are stored as the SHA-256 of a 256-bit random token, and the
//!   token only exists in the browser cookie (see [`session`]).
//! - A wrong username costs a dummy argon2 verification, so response times do
//!   not reveal which accounts exist.
//! - A disabled account is only reported as such *after* the password
//!   checked out, so the message is useful without confirming accounts to
//!   strangers.
//! - Errors carry a message and a status only; internal details go to the log
//!   (see [`error`]).

mod admin;
mod authz;
mod bootstrap;
mod error;
mod login;
pub mod oidc;
mod password;
mod rate_limit;
mod session;
pub mod shapes;
#[cfg(test)]
mod test_support;
#[cfg(test)]
mod tests;
pub(crate) mod tokens;
pub mod totp;
mod totp_admin;
pub(crate) mod totp_login;
pub(crate) mod totp_profile;

#[allow(unused_imports)] // the utoipa path items, registered in `crate::openapi`
pub use admin::{__path_create_user, __path_list_users, __path_reset_password, __path_update_user};
pub use admin::{create_user, list_users, reset_password, update_user};
pub use authz::{
    ProjectMember, ProjectRole, guard_project_creation, project_member, projects_creation_open,
};
pub use bootstrap::{Bootstrap, bootstrap_admin};
pub use error::{Error, ErrorView};
pub use login::LOGIN_PATH;
#[allow(unused_imports)] // the utoipa path items, registered in `crate::openapi`
pub use login::{__path_change_password, __path_login, __path_logout, __path_me};
pub use login::{change_password, login, logout, me};
pub use oidc::{
    __path_authorize, __path_callback, __path_create_provider, __path_delete_provider,
    __path_list_providers, __path_update_provider,
};
pub use oidc::{
    authorize, callback, create_provider, delete_provider, list_providers, update_provider,
};
pub use password::{GeneratedPassword, hash};
pub use shapes::{
    __path_create_shape_or_series, __path_delete_shape_or_series, __path_list_shapes,
    __path_set_default_shape, __path_update_shape_or_series,
};
pub use shapes::{
    create_shape_or_series, delete_shape_or_series, list_shapes, set_default_shape,
    update_shape_or_series,
};
#[allow(unused_imports)] // the utoipa path item, registered in `crate::openapi`
pub use totp_admin::__path_reset_totp;
pub use totp_admin::reset_totp;
#[allow(unused_imports)] // the utoipa path item, registered in `crate::openapi`
pub use totp_login::__path_login_totp;
pub use totp_login::{TotpLoginRequest, TotpRequired, login_totp};

use axum::Router;
use axum::extract::{FromRequestParts, Request, State};
use axum::http::request::Parts;
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::routing::{delete, get, patch, post};
use nephos_store::users::User;
use openidconnect::{Nonce, PkceCodeVerifier};
use serde::Serialize;
use std::collections::HashMap;
use std::sync::Arc;
use time::OffsetDateTime;
use tokio::sync::Mutex;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::AppState;
use crate::sse::Visibility;

/// The auth routes, sharing the caller resolution described in the module
/// documentation.
pub fn router(state: AppState) -> Router<AppState> {
    Router::new()
        .route(login::LOGIN_PATH, post(login::login))
        .route(totp_login::LOGIN_TOTP_PATH, post(totp_login::login_totp))
        .route(login::LOGOUT_PATH, post(login::logout))
        .route(login::ME_PATH, get(login::me))
        .route(login::PASSWORD_PATH, post(login::change_password))
        .route(
            tokens::TOKENS_PATH,
            get(tokens::list_tokens).post(tokens::create_token),
        )
        .route(tokens::TOKEN_PATH, delete(tokens::revoke_token))
        .route(
            admin::USERS_PATH,
            get(admin::list_users).post(admin::create_user),
        )
        .route(admin::USER_PATH, patch(admin::update_user))
        .route(admin::USER_PASSWORD_PATH, post(admin::reset_password))
        .route(
            totp_admin::USER_TOTP_RESET_PATH,
            post(totp_admin::reset_totp),
        )
        .route(
            shapes::SHAPES_PATH,
            get(shapes::list_shapes).post(shapes::create_shape_or_series),
        )
        .route(
            shapes::SHAPE_PATH,
            patch(shapes::update_shape_or_series).delete(shapes::delete_shape_or_series),
        )
        .route(shapes::SHAPES_DEFAULT_PATH, post(shapes::set_default_shape))
        .merge(oidc::router(state.clone()))
        .merge(totp_profile::router())
        .route_layer(middleware::from_fn(tokens::guard_browser_entry))
        .layer(middleware::from_fn_with_state(state, resolve_caller))
}

/// The signed-in person behind a request.
///
/// Inserted into the request extensions by [`resolve_caller`]; a route that
/// takes it as an extractor refuses an anonymous request with `401`.
#[derive(Clone, Debug)]
pub struct Caller {
    /// The user, with their admin flag and credential state.
    pub user: User,
    /// The credential that authenticated this request.
    pub credential: Credential,
}

/// Ways a caller can authenticate.
#[derive(Clone, Debug)]
pub enum Credential {
    /// A browser session identified by its cookie hash.
    Session {
        /// SHA-256 of the cookie value.
        token_hash: Vec<u8>,
    },
    /// A personal API token.
    ApiToken {
        /// The token's public metadata ID.
        id: Uuid,
    },
}

impl Caller {
    /// The cookie hash for browser operations that are bound to the session.
    pub fn session_token_hash(&self) -> Option<&[u8]> {
        match &self.credential {
            Credential::Session { token_hash } => Some(token_hash),
            Credential::ApiToken { .. } => None,
        }
    }

    /// The permanent user id (AUTH-07).
    pub fn id(&self) -> Uuid {
        self.user.id
    }

    /// Whether the caller is an administrator (ACC-02).
    pub fn is_admin(&self) -> bool {
        self.user.is_admin
    }

    /// Refuses the request unless the caller is an administrator.
    pub fn require_admin(&self) -> Result<(), Error> {
        if self.is_admin() {
            Ok(())
        } else {
            Err(Error::Forbidden)
        }
    }
}

impl FromRequestParts<AppState> for Caller {
    type Rejection = Error;

    async fn from_request_parts(
        parts: &mut Parts,
        _state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        parts
            .extensions
            .get::<Caller>()
            .cloned()
            .ok_or(Error::Unauthorized)
    }
}

/// Resolves the session cookie first, then falls back to a bearer API token.
///
/// Made [`pub(crate)`] so feature routers (such as [`crate::projects`]) can
/// resolve the caller for their own routes, the same way [`auth::router`] does.
pub(crate) async fn resolve_caller(
    State(state): State<AppState>,
    mut request: Request,
    next: Next,
) -> Response {
    if let Some(caller) = session::resolve(&state, request.headers()).await {
        let visibility = visibility_for(&caller.user);
        let extensions = request.extensions_mut();
        extensions.insert(visibility);
        extensions.insert(caller);
    }
    next.run(request).await
}

/// What a signed-in person may see on the event stream (UX-06).
///
/// Project membership arrives with issue #17; until then a signed-in person
/// who is not an administrator sees nothing (the code fails closed), and an
/// administrator sees the platform's own (project-less) events, which carry
/// no project data. A stream that cannot ask (no caller) still fails closed
/// in the handler.
fn visibility_for(user: &User) -> Visibility {
    let visibility = Visibility::projects(Vec::new());
    if user.is_admin {
        visibility.with_platform_events()
    } else {
        visibility
    }
}

/// A user as the API returns it.
///
/// This is the contract the dashboard and the CLI read
/// (`openapi/nephos.json`); `password` never appears here.
#[derive(Clone, Debug, Serialize, ToSchema)]
pub struct UserView {
    /// Permanent UUIDv7 id (AUTH-07).
    pub id: Uuid,
    /// Unique, lower-case username.
    pub username: String,
    /// First name.
    pub first_name: String,
    /// Last name.
    pub last_name: String,
    /// Contact address, if any; never used to link a login.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    /// Whether the user is an administrator.
    pub is_admin: bool,
    /// IANA time zone name (e.g. "Asia/Bangkok"). NULL = NEPHOS_DEFAULT_TZ (UX-09).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timezone: Option<String>,
    /// Theme preference: system, light, or dark (UX-07).
    pub theme: nephos_store::users::ThemeMode,
    /// Whether the account is disabled.
    pub disabled: bool,
    /// Whether the account has a local password.
    pub has_password: bool,
    /// Whether the user must change the password at the next sign-in.
    pub must_change: bool,
    /// Last successful sign-in (UTC), if any.
    #[serde(with = "time::serde::rfc3339::option")]
    pub last_login_at: Option<OffsetDateTime>,
    /// When the account was created (UTC).
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
}

impl From<&User> for UserView {
    fn from(user: &User) -> Self {
        Self {
            id: user.id,
            username: user.username.clone(),
            first_name: user.first_name.clone(),
            last_name: user.last_name.clone(),
            email: user.email.clone(),
            is_admin: user.is_admin,
            timezone: user.timezone.clone(),
            theme: user.theme,
            disabled: user.disabled,
            has_password: user.has_password,
            must_change: user.must_change,
            last_login_at: user.last_login_at,
            created_at: user.created_at,
        }
    }
}

/// The per-process auth state: the sign-in rate limiter and in-flight OIDC
/// authorization requests (state → PKCE verifier + nonce + provider).
#[derive(Clone, Debug, Default)]
pub struct AuthState {
    limiter: rate_limit::LoginLimiter,
    pending_authorizations: Arc<Mutex<HashMap<String, PendingAuthorization>>>,
}

/// An authorization request waiting for its callback from the provider.
#[derive(Debug)]
pub(crate) struct PendingAuthorization {
    pub(crate) provider_id: Uuid,
    pub(crate) code_verifier: PkceCodeVerifier,
    pub(crate) nonce: Nonce,
    /// When this request expires and may be purged, in UTC.
    pub(crate) expires_at: OffsetDateTime,
}

impl AuthState {
    /// The state a freshly started server begins with.
    pub fn new() -> Self {
        Self {
            limiter: rate_limit::LoginLimiter::default(),
            pending_authorizations: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// The sign-in limiter.
    pub(crate) fn limiter(&self) -> &rate_limit::LoginLimiter {
        &self.limiter
    }

    /// Stores an in-flight authorization request keyed by its `state` value,
    /// dropping expired entries first.
    pub(crate) async fn store_pending_authorization(
        &self,
        state: String,
        provider_id: Uuid,
        code_verifier: PkceCodeVerifier,
        nonce: Nonce,
        expires_at: OffsetDateTime,
    ) {
        let mut map = self.pending_authorizations.lock().await;
        map.retain(|_, pending| pending.expires_at > OffsetDateTime::now_utc());
        map.insert(
            state,
            PendingAuthorization {
                provider_id,
                code_verifier,
                nonce,
                expires_at,
            },
        );
    }

    /// Takes and removes the in-flight authorization request for `state`,
    /// if it has not expired.
    pub(crate) async fn take_pending_authorization(
        &self,
        state: &str,
    ) -> Option<PendingAuthorization> {
        let mut map = self.pending_authorizations.lock().await;
        let pending = map.remove(state)?;
        if pending.expires_at <= OffsetDateTime::now_utc() {
            return None;
        }
        Some(pending)
    }
}
