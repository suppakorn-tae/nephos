//! Tests for personal API token creation, listing, revocation and bearer restrictions.

use super::*;
use crate::auth::test_support::{TestServer, create_user, get_json, post_json, request, sign_in};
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
