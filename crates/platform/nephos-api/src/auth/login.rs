//! Sign-in, sign-out, "who am I" and changing your own password.
//!
//! The sign-in checks run in a deliberate order: throttle, look the user up,
//! verify the password (against a dummy hash when the account has none, so
//! the timing does not give accounts away), and only then answer that the
//! account is disabled. The response time and the message therefore tell a
//! stranger nothing they could use to enumerate accounts, while the disabled
//! user still gets a message saying what to do.

use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum_extra::extract::CookieJar;
use nephos_store::users;
use serde::Deserialize;
use utoipa::ToSchema;

use super::error::ErrorView;
use super::tokens::BrowserSession;
use super::{Caller, Error, UserView, password, session};
use crate::AppState;

/// Path of `POST /api/auth/login`.
pub const LOGIN_PATH: &str = "/api/auth/login";
/// Path of `POST /api/auth/logout`.
pub const LOGOUT_PATH: &str = "/api/auth/logout";
/// Path of `GET /api/auth/me`.
pub const ME_PATH: &str = "/api/auth/me";
/// Path of `POST /api/auth/password`.
pub const PASSWORD_PATH: &str = "/api/auth/password";

/// Body of `POST /api/auth/login`.
#[derive(Debug, Deserialize, ToSchema)]
pub struct LoginRequest {
    /// The username; case and surrounding spaces do not matter.
    pub username: String,
    /// The password.
    pub password: String,
}

/// Body of `POST /api/auth/password`.
#[derive(Debug, Deserialize, ToSchema)]
pub struct ChangePasswordRequest {
    /// The password in use now.
    pub current: String,
    /// The new password.
    pub new: String,
}

/// `POST /api/auth/login` — sign in with a local password.
///
/// On success the answer sets the `__Host-nephos` session cookie (host-only,
/// `Secure`, `HttpOnly`, `SameSite=Strict`, EP-08) with a fresh random token
/// and returns the user. A session cookie the request already carried is
/// replaced, so a token planted before sign-in is useless (session fixation).
///
/// Failed attempts are rate limited per username and per (username, client
/// address); over the limit the answer is `429` with `Retry-After`.
#[utoipa::path(
    post,
    path = "/api/auth/login",
    tag = "auth",
    request_body = LoginRequest,
    responses(
        (status = 200, description = "Signed in; the answer sets the session cookie", body = UserView),
        (status = 401, description = "The username or password is wrong", body = ErrorView),
        (status = 403, description = "The account is disabled", body = ErrorView),
        (status = 429, description = "Too many failed attempts; see Retry-After", body = ErrorView)
    )
)]
pub async fn login(
    State(state): State<AppState>,
    headers: HeaderMap,
    jar: CookieJar,
    Json(body): Json<LoginRequest>,
) -> Result<(CookieJar, Json<UserView>), Error> {
    let username = users::normalize_username(&body.username);
    if username.is_empty() || body.password.is_empty() {
        return Err(Error::InvalidCredentials);
    }

    let address = session::client_ip(&headers);
    let limiter = state.auth().limiter();
    if let Some(retry_after) = limiter.retry_after(&username, address) {
        return Err(Error::TooManyAttempts { retry_after });
    }

    let pool = state.db().pool();
    let found = users::find_by_username(pool, &username).await?;
    let Some(user) = found else {
        password::verify_dummy(&body.password);
        limiter.record_failure(&username, address);
        return Err(Error::InvalidCredentials);
    };
    let credential = users::password_credential(pool, user.id).await?;
    let Some(verified) = credential
        .as_ref()
        .filter(|credential| password::verify(&credential.hash, &body.password))
    else {
        if credential.is_none() {
            password::verify_dummy(&body.password);
        }
        limiter.record_failure(&username, address);
        return Err(Error::InvalidCredentials);
    };
    if user.disabled {
        return Err(Error::AccountDisabled);
    }

    let replace = session::cookie_hash(&jar);
    let cookie = session::start_password(
        &state,
        user.id,
        &headers,
        replace.as_deref(),
        &verified.hash,
    )
    .await?;
    limiter.record_success(&username, address);
    users::record_login(pool, user.id).await?;
    let user = users::get(pool, user.id).await?;
    Ok((jar.add(cookie), Json(UserView::from(&user))))
}

/// `POST /api/auth/logout` — end the session and clear the cookie.
///
/// Anonymous requests also receive `204`, so signing out twice is harmless.
#[utoipa::path(
    post,
    path = "/api/auth/logout",
    tag = "auth",
    responses(
        (status = 204, description = "Signed out; the answer clears the session cookie"),
        (status = 403, description = "This action needs a browser session", body = ErrorView),
        (status = 500, description = "The database is not reachable", body = ErrorView)
    )
)]
pub async fn logout(
    State(state): State<AppState>,
    jar: CookieJar,
) -> Result<(CookieJar, StatusCode), Error> {
    let cleared = session::end(&state, &jar).await?;
    Ok((jar.add(cleared), StatusCode::NO_CONTENT))
}

/// `GET /api/auth/me` — the signed-in user.
#[utoipa::path(
    get,
    path = "/api/auth/me",
    tag = "auth",
    responses(
        (status = 200, description = "The signed-in user", body = UserView),
        (status = 401, description = "Not signed in", body = ErrorView)
    )
)]
pub async fn me(caller: Caller) -> Json<UserView> {
    Json(UserView::from(&caller.user))
}

/// `POST /api/auth/password` — change your own password.
///
/// The current password must be given, the new one must satisfy the policy,
/// and every other session and API token is ended. The session making the
/// change stays signed in and `must_change` is cleared.
#[utoipa::path(
    post,
    path = "/api/auth/password",
    tag = "auth",
    request_body = ChangePasswordRequest,
    responses(
        (status = 204, description = "The password is changed"),
        (status = 400, description = "The request cannot be used", body = ErrorView),
        (status = 401, description = "Not signed in, or the current password is wrong", body = ErrorView),
        (status = 403, description = "This action needs a browser session", body = ErrorView),
        (status = 422, description = "The new password is outside the policy", body = ErrorView)
    )
)]
pub async fn change_password(
    State(state): State<AppState>,
    session: BrowserSession,
    Json(body): Json<ChangePasswordRequest>,
) -> Result<StatusCode, Error> {
    let pool = state.db().pool();
    let Some(credential) = users::password_credential(pool, session.user_id).await? else {
        return Err(Error::BadRequest(
            "this account has no local password; an administrator can set one",
        ));
    };
    if !password::verify(&credential.hash, &body.current) {
        return Err(Error::InvalidCredentials);
    }
    password::validate(&body.new)?;
    if body.new == body.current {
        return Err(Error::BadRequest(
            "the new password must be different from the current one",
        ));
    }
    let hash = password::hash(&body.new)?;
    users::set_password_and_end_credentials(pool, session.user_id, &hash, &session.token_hash)
        .await
        .map_err(|error| match error {
            users::Error::NotFound(_) => Error::Unauthorized,
            other => other.into(),
        })?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::test_support::{TestServer, create_user, post_json, sign_in};
    use crate::auth::tests::PASSWORD;
    use serde_json::json;
    use std::time::Duration;

    #[tokio::test]
    async fn password_login_rejects_a_credential_replaced_during_sign_in() {
        let Some(server) = TestServer::start().await else {
            return;
        };
        let user = create_user(&server.state, "tae", PASSWORD, false).await;
        sign_in(&server, "tae", PASSWORD).await;
        let mut reset = server.pool().begin().await.expect("begin reset");
        // Block both the old insert's foreign-key check and the user lock in
        // the guarded path. Neither can proceed until the new hash commits.
        let blocker: i32 =
            sqlx::query_scalar("select pg_backend_pid() from users where id = $1 for update")
                .bind(user.id)
                .fetch_one(&mut *reset)
                .await
                .expect("lock user");
        let hash = password::hash("another good password").expect("replacement hash");
        sqlx::query("update password_credentials set password_hash = $2 where user_id = $1")
            .bind(user.id)
            .bind(&hash)
            .execute(&mut *reset)
            .await
            .expect("replace password");
        sqlx::query("delete from sessions where user_id = $1")
            .bind(user.id)
            .execute(&mut *reset)
            .await
            .expect("revoke existing sessions");
        let (response, ()) = tokio::join!(
            post_json(
                &server,
                LOGIN_PATH,
                json!({"username": "tae", "password": PASSWORD}),
                None,
            ),
            async {
                tokio::time::timeout(Duration::from_secs(15), async {
                    loop {
                        let waiting: bool = sqlx::query_scalar(
                            "select exists (select from pg_stat_activity \
                             where datname = current_database() and $1 = any(pg_blocking_pids(pid)))",
                        )
                        .bind(blocker)
                        .fetch_one(server.pool())
                        .await
                        .expect("check login is waiting");
                        if waiting {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .expect("login reached the user lock after verifying the old password");
                reset.commit().await.expect("commit reset");
            }
        );
        assert_eq!(response.status, StatusCode::UNAUTHORIZED);
        assert!(response.set_cookie().is_none());
        let session_count: i64 = sqlx::query_scalar("select count(*) from sessions")
            .fetch_one(server.pool())
            .await
            .expect("count sessions");
        assert_eq!(session_count, 0);
    }
}
