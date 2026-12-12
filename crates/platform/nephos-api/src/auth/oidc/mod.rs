//! OpenID Connect sign-in: any provider, linking, just-in-time users
//! (AUTH-02, AUTH-03, AUTH-04).
//!
//! Routes:
//! - `GET|POST|PATCH|DELETE /api/auth/providers` — administrator CRUD for
//!   OpenID Connect providers (discovery URL, client ID, secret held in the
//!   encrypted secrets store, NFR-02);
//! - `GET /api/auth/oidc/{provider}/authorize` — start an authorization-code
//!   flow with PKCE, redirecting to the provider;
//! - `GET /api/auth/oidc/callback` — finish the flow, validate the ID token's
//!   issuer and subject, link or just-in-time create a user, and start a
//!   session. E-mail is never used to link accounts (only issuer + sub).
//!
//! Caller resolution (the session cookie → [`crate::auth::Caller`]) is applied
//! by [`crate::auth::router`] to every route mounted here, so the provider
//! administration routes can require an administrator while authorize and
//! callback stay public.

use axum::Router;
use axum::routing::{get, patch};

use crate::AppState;

mod authorize;
mod callback;
pub mod group_claims;
mod providers;

pub const PROVIDERS_PATH: &str = "/api/auth/providers";
pub const PROVIDER_PATH: &str = "/api/auth/providers/{id}";
pub const OIDC_AUTHORIZE_PATH: &str = "/api/auth/oidc/{provider}/authorize";
pub const OIDC_CALLBACK_PATH: &str = "/api/auth/oidc/callback";

pub use authorize::authorize;
pub use callback::callback;
pub use providers::{
    ProviderView, create_provider, delete_provider, list_providers, update_provider,
};

#[allow(unused_imports)] // the utoipa path items, registered in `crate::openapi`
pub use authorize::__path_authorize;
#[allow(unused_imports)] // the utoipa path items, registered in `crate::openapi`
pub use callback::__path_callback;
#[allow(unused_imports)] // the utoipa path items, registered in `crate::openapi`
pub use providers::{
    __path_create_provider, __path_delete_provider, __path_list_providers, __path_update_provider,
};

/// The OIDC routes. Provider administration requires an administrator; the
/// authorize and callback routes are public (they are the entry and return
/// point of a browser-based sign-in).
pub fn router(state: AppState) -> Router<AppState> {
    Router::new()
        .route(PROVIDERS_PATH, get(list_providers).post(create_provider))
        .route(
            PROVIDER_PATH,
            patch(update_provider).delete(delete_provider),
        )
        .route(OIDC_AUTHORIZE_PATH, get(authorize))
        .route(OIDC_CALLBACK_PATH, get(callback))
        .with_state(state)
}
