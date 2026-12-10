//! Personal API tokens: browser-only management and bearer authentication.

use axum::Json;
use axum::extract::{
    FromRequestParts, MatchedPath, Path, Request, State, rejection::JsonRejection,
};
use axum::http::{HeaderMap, StatusCode, header, request::Parts};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use nephos_store::users::{self, ApiToken};
use rand::{TryRng as _, rngs::SysRng};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use utoipa::ToSchema;
use uuid::Uuid;

use super::{Caller, Credential, Error, ErrorView, login, oidc, session};
use crate::AppState;

pub(super) const TOKENS_PATH: &str = "/api/profile/tokens";
pub(super) const TOKEN_PATH: &str = "/api/profile/tokens/{id}";
const PREFIX: &str = "nph_";

/// Extracts a live browser session for actions that need one.
pub struct BrowserSession {
    pub(super) user_id: Uuid,
    pub(super) token_hash: Vec<u8>,
}

impl FromRequestParts<AppState> for BrowserSession {
    type Rejection = Response;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let caller = Caller::from_request_parts(parts, state)
            .await
            .map_err(IntoResponse::into_response)?;
        let Credential::Session { token_hash } = caller.credential else {
            return Err(browser_session_required());
        };
        Ok(Self {
            user_id: caller.user.id,
            token_hash,
        })
    }
}

pub(crate) fn browser_session_required() -> Response {
    let body = ErrorView {
        error: "this action needs a browser session".to_owned(),
    };
    (StatusCode::FORBIDDEN, Json(body)).into_response()
}

/// Logout and OIDC still accept anonymous browser requests.
pub(super) async fn guard_browser_entry(request: Request, next: Next) -> Response {
    if matches!(
        request
            .extensions()
            .get::<MatchedPath>()
            .map(MatchedPath::as_str),
        Some(login::LOGOUT_PATH | oidc::OIDC_AUTHORIZE_PATH | oidc::OIDC_CALLBACK_PATH)
    ) && let Some(caller) = request.extensions().get::<Caller>()
        && caller.session_token_hash().is_none()
    {
        return browser_session_required();
    }
    next.run(request).await
}

pub(super) async fn bearer_caller(state: &AppState, headers: &HeaderMap) -> Option<Caller> {
    let hash = session::token_hash(bearer_token(headers)?);
    let (id, user) = users::api_token_user(state.db().pool(), &hash)
        .await
        .inspect_err(|_| tracing::error!("personal API token lookup failed"))
        .ok()??;
    Some(Caller {
        user,
        credential: Credential::ApiToken { id },
    })
}

fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    let mut values = headers.get_all(header::AUTHORIZATION).iter();
    let (scheme, value) = values.next()?.to_str().ok()?.split_once(' ')?;
    if values.next().is_some() || !scheme.eq_ignore_ascii_case("Bearer") {
        return None;
    }
    let value = value.trim_start_matches(' ');
    let encoded = value.strip_prefix(PREFIX)?;
    (encoded.len() == 43 && URL_SAFE_NO_PAD.decode(encoded).ok()?.len() == session::TOKEN_BYTES)
        .then_some(value)
}

/// A token listed on the owner's profile.
#[derive(Serialize, ToSchema)]
pub(crate) struct ApiTokenView {
    id: Uuid,
    name: String,
    #[serde(with = "time::serde::rfc3339")]
    created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    expires_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339::option")]
    #[schema(required = true)]
    last_used_at: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339::option")]
    #[schema(required = true)]
    revoked_at: Option<OffsetDateTime>,
}

impl From<ApiToken> for ApiTokenView {
    fn from(token: ApiToken) -> Self {
        Self {
            id: token.id,
            name: token.name,
            created_at: token.created_at,
            expires_at: token.expires_at,
            last_used_at: token.last_used_at,
            revoked_at: token.revoked_at,
        }
    }
}

/// The name and lifetime of a new personal API token.
#[derive(Deserialize, ToSchema)]
pub(crate) struct CreateTokenRequest {
    /// A name unique to the owner, 1–64 characters after trimming and without control characters.
    name: String,
    #[schema(minimum = 1, maximum = 365)]
    expires_in_days: i32,
}

/// The one-time response that contains the new token.
#[derive(Serialize, ToSchema)]
pub(crate) struct CreateTokenResponse {
    id: Uuid,
    name: String,
    #[serde(with = "time::serde::rfc3339")]
    expires_at: OffsetDateTime,
    token: String,
}

#[utoipa::path(
    get, path = "/api/profile/tokens", tag = "auth",
    operation_id = "list_api_tokens",
    responses(
        (status = 200, description = "The caller's personal API tokens", body = [ApiTokenView]),
        (status = 401, description = "Not signed in", body = ErrorView),
        (status = 403, description = "This action needs a browser session", body = ErrorView)
    )
)]
pub(crate) async fn list_tokens(
    State(state): State<AppState>,
    session: BrowserSession,
) -> Result<Json<Vec<ApiTokenView>>, Error> {
    let tokens = users::list_api_tokens(state.db().pool(), session.user_id).await?;
    Ok(Json(tokens.into_iter().map(ApiTokenView::from).collect()))
}

#[utoipa::path(
    post, path = "/api/profile/tokens", tag = "auth",
    operation_id = "create_api_token",
    request_body = CreateTokenRequest,
    responses(
        (status = 201, description = "Created; save the token now", body = CreateTokenResponse),
        (status = 400, description = "Invalid name or expiry", body = ErrorView),
        (status = 401, description = "Not signed in", body = ErrorView),
        (status = 403, description = "This action needs a browser session", body = ErrorView),
        (status = 409, description = "The name is already in use", body = ErrorView)
    )
)]
pub(crate) async fn create_token(
    State(state): State<AppState>,
    session: BrowserSession,
    body: Result<Json<CreateTokenRequest>, JsonRejection>,
) -> Result<impl IntoResponse, Error> {
    let Json(body) = body.map_err(|_| Error::BadRequest("a token name and expiry are required"))?;
    let name = body.name.trim();
    if !(1..=64).contains(&name.chars().count()) {
        return Err(Error::BadRequest("a token name must be 1 to 64 characters"));
    }
    if name.chars().any(char::is_control) {
        return Err(Error::BadRequest(
            "a token name cannot contain control characters",
        ));
    }
    if !(1..=365).contains(&body.expires_in_days) {
        return Err(Error::BadRequest("token expiry must be 1 to 365 days"));
    }
    let mut bytes = [0u8; session::TOKEN_BYTES];
    SysRng
        .try_fill_bytes(&mut bytes)
        .map_err(|_| Error::Internal("could not generate a personal API token".to_owned()))?;
    let token = format!("{PREFIX}{}", URL_SAFE_NO_PAD.encode(bytes));
    let stored = users::create_api_token(
        state.db().pool(),
        session.user_id,
        &session.token_hash,
        name,
        &session::token_hash(&token),
        body.expires_in_days,
    )
    .await
    .map_err(|error| match error {
        users::Error::NotFound(_) => Error::Unauthorized,
        _ => Error::Internal("could not store a personal API token".to_owned()),
    })?
    .ok_or(Error::Conflict("a token with this name already exists"))?;
    Ok((
        StatusCode::CREATED,
        [(header::CACHE_CONTROL, "no-store")],
        Json(CreateTokenResponse {
            id: stored.id,
            name: stored.name,
            expires_at: stored.expires_at,
            token,
        }),
    ))
}

#[utoipa::path(
    delete, path = "/api/profile/tokens/{id}", tag = "auth",
    operation_id = "revoke_api_token",
    params(("id" = Uuid, Path, description = "The token's ID")),
    responses(
        (status = 204, description = "Token revoked"),
        (status = 401, description = "Not signed in", body = ErrorView),
        (status = 403, description = "This action needs a browser session", body = ErrorView),
        (status = 404, description = "No token with this ID belongs to the caller", body = ErrorView)
    )
)]
pub(crate) async fn revoke_token(
    State(state): State<AppState>,
    session: BrowserSession,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, Error> {
    if !users::revoke_api_token(state.db().pool(), session.user_id, id).await? {
        return Err(Error::NotFound);
    }
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::test_support::{
        TestServer, create_user, get_json, post_json, request, sign_in,
    };
    use crate::auth::tests::{PASSWORD, assert_token_unauthorized, bearer, create_api_token};
    use axum::http::Method;
    use serde_json::json;

    async fn login_user(server: &TestServer, name: &str) -> String {
        create_user(&server.state, name, PASSWORD, false).await;
        sign_in(server, name, PASSWORD).await
    }

    #[tokio::test]
    async fn token_is_shown_once_and_creation_validates_inputs() {
        let Some(server) = TestServer::start().await else {
            return;
        };
        let cookie = login_user(&server, "tae").await;
        let (id, token) = create_api_token(&server, &cookie).await;
        assert!(
            token
                .strip_prefix(PREFIX)
                .and_then(|s| URL_SAFE_NO_PAD.decode(s).ok())
                .is_some_and(|bytes| bytes.len() == session::TOKEN_BYTES)
        );
        let hash: Vec<u8> = sqlx::query_scalar("select token_hash from api_tokens where id = $1")
            .bind(id)
            .fetch_one(server.pool())
            .await
            .expect("hash");
        assert!(hash == session::token_hash(&token));
        let listed = get_json(&server, TOKENS_PATH, Some(&cookie)).await;
        assert_eq!(listed.status, StatusCode::OK);
        let list = listed.json();
        let row = &list[0];
        assert_eq!(row["id"], id.to_string());
        assert_eq!(row["name"], "scripts");
        assert!(row["created_at"].is_string() && row["expires_at"].is_string());
        assert_eq!(row.as_object().expect("metadata").len(), 6);
        assert!(row["last_used_at"].is_null() && row["revoked_at"].is_null());
        assert!(!listed.text.contains(&token));
        for (body, status) in [
            (
                json!({"name": " scripts ", "expires_in_days": 1}),
                StatusCode::CONFLICT,
            ),
            (
                json!({"name": " " , "expires_in_days": 1}),
                StatusCode::BAD_REQUEST,
            ),
            (
                json!({"name": "é".repeat(65), "expires_in_days": 1}),
                StatusCode::BAD_REQUEST,
            ),
            (json!({"name": "new"}), StatusCode::BAD_REQUEST),
            (
                json!({"name": "new", "expires_in_days": 0}),
                StatusCode::BAD_REQUEST,
            ),
            (
                json!({"name": "new", "expires_in_days": 366}),
                StatusCode::BAD_REQUEST,
            ),
            (
                json!({"name": "é".repeat(64), "expires_in_days": 365}),
                StatusCode::CREATED,
            ),
        ] {
            assert_eq!(
                post_json(&server, TOKENS_PATH, body, Some(&cookie))
                    .await
                    .status,
                status
            );
        }
        let body = json!({"name": "  build bot\t", "expires_in_days": 1});
        let created = post_json(&server, TOKENS_PATH, body, Some(&cookie)).await;
        assert_eq!(created.status, StatusCode::CREATED);
        assert_eq!(created.json()["name"], "build bot");
        for name in ["bad\0name", "bad\u{7f}name"] {
            let body = json!({"name": name, "expires_in_days": 1});
            assert_eq!(
                post_json(&server, TOKENS_PATH, body, Some(&cookie))
                    .await
                    .status,
                StatusCode::BAD_REQUEST,
                "{name:?}"
            );
        }
    }

    #[tokio::test]
    async fn only_the_owner_can_revoke_and_revocation_is_idempotent() {
        let Some(server) = TestServer::start().await else {
            return;
        };
        let cookie = login_user(&server, "tae").await;
        let other = login_user(&server, "other").await;
        let (id, token) = create_api_token(&server, &cookie).await;
        assert_eq!(
            get_json(&server, TOKENS_PATH, Some(&other)).await.json(),
            json!([])
        );
        let path = format!("{TOKENS_PATH}/{id}");
        for (session, status) in [
            (&other, StatusCode::NOT_FOUND),
            (&cookie, StatusCode::NO_CONTENT),
            (&cookie, StatusCode::NO_CONTENT),
        ] {
            assert_eq!(
                server
                    .send(request(Method::DELETE, &path, None, Some(session)))
                    .await
                    .status,
                status
            );
        }
        assert_token_unauthorized(&server, &token).await;
    }

    #[tokio::test]
    async fn bearer_cannot_use_any_browser_session_route() {
        let Some(server) = TestServer::start().await else {
            return;
        };
        let cookie = login_user(&server, "tae").await;
        let (id, token) = create_api_token(&server, &cookie).await;
        for (method, path) in [
            (Method::POST, login::LOGOUT_PATH.to_owned()),
            (Method::POST, login::PASSWORD_PATH.to_owned()),
            (Method::GET, TOKENS_PATH.to_owned()),
            (Method::POST, TOKENS_PATH.to_owned()),
            (Method::DELETE, format!("{TOKENS_PATH}/{id}")),
            (Method::GET, format!("/api/auth/oidc/{id}/authorize")),
            (Method::GET, oidc::OIDC_CALLBACK_PATH.to_owned()),
            (Method::GET, format!("/console/{id}")),
            (Method::GET, format!("/console/{id}?kind=invalid")),
            (Method::GET, "/console/invalid".to_owned()),
        ] {
            let response = bearer(&server, method, &path, None, &token).await;
            assert_eq!(response.status, StatusCode::FORBIDDEN, "{path}");
            assert_eq!(
                response.json()["error"],
                "this action needs a browser session",
                "{path}"
            );
        }
    }
}
