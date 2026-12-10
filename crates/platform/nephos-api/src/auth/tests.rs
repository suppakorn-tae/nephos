//! End-to-end tests of the auth routes through the real router and a real
//! database.
//!
//! Each test starts its own server ([`TestServer`]) and returns early when no
//! test PostgreSQL is reachable. They cover the promises of issue #15: a
//! disabled user cannot sign in, an admin login always stays available,
//! session fixation and the cookie's CSRF attributes.

use axum::http::StatusCode;
use serde_json::json;
use uuid::Uuid;

use super::admin::USERS_PATH;
use super::login::{LOGIN_PATH, LOGOUT_PATH, ME_PATH, PASSWORD_PATH};
use super::test_support::{
    TestResponse, TestServer, create_user, get_json, patch_json, post_json, request, set_disabled,
    sign_in,
};
use super::tokens::TOKENS_PATH;
use axum::http::Method as HttpMethod;

/// A password that satisfies the policy.
pub(super) const PASSWORD: &str = "correct horse battery";

pub(super) async fn create_api_token(server: &TestServer, cookie: &str) -> (Uuid, String) {
    let response = post_json(
        server,
        TOKENS_PATH,
        json!({"name": "  scripts  ", "expires_in_days": 7}),
        Some(cookie),
    )
    .await;
    assert_eq!(response.status, StatusCode::CREATED);
    assert_eq!(
        response.headers[axum::http::header::CACHE_CONTROL],
        "no-store"
    );
    let body = response.json();
    (
        body["id"]
            .as_str()
            .expect("token id")
            .parse()
            .expect("UUID"),
        body["token"].as_str().expect("token").to_owned(),
    )
}

pub(super) async fn bearer(
    server: &TestServer,
    method: HttpMethod,
    path: &str,
    body: Option<&serde_json::Value>,
    token: &str,
) -> TestResponse {
    let mut request = request(method, path, body, None);
    request.headers_mut().insert(
        axum::http::header::AUTHORIZATION,
        format!("Bearer {token}").parse().expect("a header value"),
    );
    server.send(request).await
}

pub(super) async fn assert_token_unauthorized(server: &TestServer, token: &str) {
    assert_eq!(
        bearer(server, HttpMethod::GET, ME_PATH, None, token)
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn non_admin_bearer_cannot_list_users() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    create_user(&server.state, "tae", PASSWORD, false).await;
    let cookie = sign_in(&server, "tae", PASSWORD).await;
    let (_, token) = create_api_token(&server, &cookie).await;
    let response = bearer(&server, HttpMethod::GET, USERS_PATH, None, &token).await;
    assert_eq!(response.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn bearer_uses_its_owners_project_role() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let owner = create_user(&server.state, "owner", PASSWORD, false).await;
    let user = create_user(&server.state, "tae", PASSWORD, false).await;
    let cookie = sign_in(&server, "tae", PASSWORD).await;
    let (_, token) = create_api_token(&server, &cookie).await;
    let project =
        nephos_store::projects::create_project(server.pool(), "test-project", None, owner.id, None)
            .await
            .expect("project");
    let path = format!("/api/projects/{}", project.id);
    assert_eq!(
        bearer(&server, HttpMethod::GET, &path, None, &token)
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    nephos_store::projects::add_member(server.pool(), project.id, user.id, "viewer", owner.id)
        .await
        .expect("viewer");
    assert_eq!(
        bearer(&server, HttpMethod::GET, &path, None, &token)
            .await
            .status,
        StatusCode::OK
    );
    assert_eq!(
        bearer(
            &server,
            HttpMethod::PATCH,
            &path,
            Some(&json!({"description": "changed"})),
            &token
        )
        .await
        .status,
        StatusCode::FORBIDDEN
    );
}

/// Signs in as a fresh administrator and returns the session token.
async fn admin(server: &TestServer) -> String {
    create_user(&server.state, "root", PASSWORD, true).await;
    sign_in(server, "root", PASSWORD).await
}

#[tokio::test]
async fn a_sign_in_sets_the_locked_down_cookie_and_stores_only_the_hash() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    create_user(&server.state, "tae", PASSWORD, false).await;

    // Case and surrounding spaces do not matter (AUTH-07).
    let response = post_json(
        &server,
        LOGIN_PATH,
        json!({"username": " TAE ", "password": PASSWORD}),
        None,
    )
    .await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text);
    assert!(response.text.contains("\"username\":\"tae\""));
    assert!(!response.text.contains(PASSWORD), "no password is echoed");

    // EP-08: the cookie is host-only, Secure, HttpOnly and SameSite=Strict.
    let cookie = response.set_cookie().expect("a session cookie");
    for attribute in [
        "__Host-nephos=",
        "Secure",
        "HttpOnly",
        "SameSite=Strict",
        "Path=/",
    ] {
        assert!(cookie.contains(attribute), "{attribute} missing: {cookie}");
    }

    // Only the SHA-256 of the token is stored, never the token.
    let token = response.token().expect("a token");
    let stored: Vec<Vec<u8>> = sqlx::query_scalar("select token_hash from sessions")
        .fetch_all(server.pool())
        .await
        .expect("read sessions");
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].len(), 32);
    assert_ne!(
        stored[0],
        token.as_bytes(),
        "the token itself is not stored"
    );

    let me = get_json(&server, ME_PATH, Some(&token)).await;
    assert_eq!(me.status, StatusCode::OK, "{}", me.text);
    assert_eq!(me.json()["username"], "tae");
    assert_eq!(me.json()["must_change"], false);
    assert_eq!(me.json()["has_password"], true);
    // Timestamps are RFC 3339 UTC strings, as the OpenAPI document promises.
    assert!(
        me.json()["created_at"]
            .as_str()
            .is_some_and(|at| at.ends_with('Z')),
        "{}",
        me.text
    );
    assert!(
        me.json()["last_login_at"].as_str().is_some(),
        "the sign-in was recorded: {}",
        me.text
    );
}

#[tokio::test]
async fn a_wrong_password_and_an_unknown_user_answer_the_same() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    create_user(&server.state, "tae", PASSWORD, false).await;
    let wrong = post_json(
        &server,
        LOGIN_PATH,
        json!({"username": "tae", "password": "not the password"}),
        None,
    )
    .await;
    let unknown = post_json(
        &server,
        LOGIN_PATH,
        json!({"username": "nobody", "password": "not the password"}),
        None,
    )
    .await;
    assert_eq!(wrong.status, StatusCode::UNAUTHORIZED);
    assert_eq!(unknown.status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        wrong.text, unknown.text,
        "the answer does not say whether the username exists"
    );
    let sessions: i64 = sqlx::query_scalar("select count(*) from sessions")
        .fetch_one(server.pool())
        .await
        .expect("count sessions");
    assert_eq!(sessions, 0);
}

#[tokio::test]
async fn a_disabled_user_cannot_sign_in() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let user = create_user(&server.state, "tae", PASSWORD, false).await;
    set_disabled(&server.state, &user, true).await;

    let response = post_json(
        &server,
        LOGIN_PATH,
        json!({"username": "tae", "password": PASSWORD}),
        None,
    )
    .await;
    assert_eq!(response.status, StatusCode::FORBIDDEN);
    assert!(response.text.contains("disabled"), "{}", response.text);
    let sessions: i64 = sqlx::query_scalar("select count(*) from sessions")
        .fetch_one(server.pool())
        .await
        .expect("count sessions");
    assert_eq!(sessions, 0, "no session is created");
}

#[tokio::test]
async fn signing_in_again_replaces_the_session_it_was_handed() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    create_user(&server.state, "tae", PASSWORD, false).await;
    let planted = sign_in(&server, "tae", PASSWORD).await;

    // The planted token is handed back at the next sign-in. The session it
    // names must not survive, and the answer must carry a different one
    // (session fixation).
    let response = post_json(
        &server,
        LOGIN_PATH,
        json!({"username": "tae", "password": PASSWORD}),
        Some(&planted),
    )
    .await;
    assert_eq!(response.status, StatusCode::OK);
    let fresh = response.token().expect("a token");
    assert_ne!(planted, fresh);

    assert_eq!(
        get_json(&server, ME_PATH, Some(&planted)).await.status,
        StatusCode::UNAUTHORIZED,
        "the planted session is gone"
    );
    assert_eq!(
        get_json(&server, ME_PATH, Some(&fresh)).await.status,
        StatusCode::OK
    );
}

#[tokio::test]
async fn session_tokens_only_work_in_the_session_cookie() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    create_user(&server.state, "tae", PASSWORD, false).await;
    let token = sign_in(&server, "tae", PASSWORD).await;

    assert_eq!(
        get_json(&server, ME_PATH, None).await.status,
        StatusCode::UNAUTHORIZED
    );

    let response = bearer(&server, HttpMethod::GET, ME_PATH, None, &token).await;
    assert_eq!(
        response.status,
        StatusCode::UNAUTHORIZED,
        "a session token is not a bearer credential"
    );

    // Nor does a token in a query parameter work.
    let response = get_json(&server, &format!("{ME_PATH}?token={token}"), None).await;
    assert_eq!(response.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn signing_out_ends_the_session_and_clears_the_cookie() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    create_user(&server.state, "tae", PASSWORD, false).await;
    let token = sign_in(&server, "tae", PASSWORD).await;

    let response = post_json(&server, LOGOUT_PATH, json!({}), Some(&token)).await;
    assert_eq!(response.status, StatusCode::NO_CONTENT);
    let cleared = response.set_cookie().expect("a clearing cookie");
    assert!(cleared.contains("Max-Age=0"), "{cleared}");
    assert!(cleared.contains("SameSite=Strict"), "{cleared}");
    assert_eq!(
        get_json(&server, ME_PATH, Some(&token)).await.status,
        StatusCode::UNAUTHORIZED
    );

    // Signing out twice is harmless.
    let again = post_json(&server, LOGOUT_PATH, json!({}), Some(&token)).await;
    assert_eq!(again.status, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn failed_attempts_are_rate_limited() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    create_user(&server.state, "tae", PASSWORD, false).await;
    for attempt in 1..=super::rate_limit::FAILURES_PER_ADDRESS {
        let response = post_json(
            &server,
            LOGIN_PATH,
            json!({"username": "tae", "password": "wrong password"}),
            None,
        )
        .await;
        assert_eq!(
            response.status,
            StatusCode::UNAUTHORIZED,
            "attempt {attempt} is a normal refusal"
        );
    }
    // The right password is refused too, until the window ends.
    let limited = post_json(
        &server,
        LOGIN_PATH,
        json!({"username": "tae", "password": PASSWORD}),
        None,
    )
    .await;
    assert_eq!(limited.status, StatusCode::TOO_MANY_REQUESTS);
    assert!(limited.text.contains("wait"), "{}", limited.text);
    assert!(
        limited.retry_after().is_some_and(|seconds| seconds > 0),
        "Retry-After is set: {:?}",
        limited.headers
    );
    // Another account from the same place is not affected.
    create_user(&server.state, "someone", PASSWORD, false).await;
    assert_eq!(
        post_json(
            &server,
            LOGIN_PATH,
            json!({"username": "someone", "password": PASSWORD}),
            None,
        )
        .await
        .status,
        StatusCode::OK
    );
}

#[tokio::test]
async fn a_person_can_change_their_own_password() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    create_user(&server.state, "tae", PASSWORD, false).await;
    let token = sign_in(&server, "tae", PASSWORD).await;

    let too_short = post_json(
        &server,
        PASSWORD_PATH,
        json!({"current": PASSWORD, "new": "short"}),
        Some(&token),
    )
    .await;
    assert_eq!(too_short.status, StatusCode::UNPROCESSABLE_ENTITY);

    let wrong_current = post_json(
        &server,
        PASSWORD_PATH,
        json!({"current": "not the password", "new": "another good password"}),
        Some(&token),
    )
    .await;
    assert_eq!(wrong_current.status, StatusCode::UNAUTHORIZED);

    let changed = post_json(
        &server,
        PASSWORD_PATH,
        json!({"current": PASSWORD, "new": "another good password"}),
        Some(&token),
    )
    .await;
    assert_eq!(changed.status, StatusCode::NO_CONTENT);
    assert_eq!(
        get_json(&server, ME_PATH, Some(&token)).await.status,
        StatusCode::OK,
        "the session that changed the password stays signed in"
    );
    assert_eq!(
        post_json(
            &server,
            LOGIN_PATH,
            json!({"username": "tae", "password": PASSWORD}),
            None,
        )
        .await
        .status,
        StatusCode::UNAUTHORIZED,
        "the old password no longer works"
    );
    assert_eq!(
        post_json(
            &server,
            LOGIN_PATH,
            json!({"username": "tae", "password": "another good password"}),
            None,
        )
        .await
        .status,
        StatusCode::OK
    );
}

#[tokio::test]
async fn changing_the_password_ends_other_sessions_and_tokens() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    create_user(&server.state, "tae", PASSWORD, false).await;
    let phone = sign_in(&server, "tae", PASSWORD).await;
    let laptop = sign_in(&server, "tae", PASSWORD).await;
    let (_, token) = create_api_token(&server, &laptop).await;

    let changed = post_json(
        &server,
        PASSWORD_PATH,
        json!({"current": PASSWORD, "new": "another good password"}),
        Some(&laptop),
    )
    .await;
    assert_eq!(changed.status, StatusCode::NO_CONTENT);
    assert_token_unauthorized(&server, &token).await;
    assert_eq!(
        get_json(&server, ME_PATH, Some(&laptop)).await.status,
        StatusCode::OK
    );
    assert_eq!(
        get_json(&server, ME_PATH, Some(&phone)).await.status,
        StatusCode::UNAUTHORIZED,
        "the other session ends"
    );
}

#[tokio::test]
async fn only_an_admin_can_manage_users() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    assert_eq!(
        get_json(&server, USERS_PATH, None).await.status,
        StatusCode::UNAUTHORIZED
    );
    create_user(&server.state, "tae", PASSWORD, false).await;
    let token = sign_in(&server, "tae", PASSWORD).await;
    let forbidden = get_json(&server, USERS_PATH, Some(&token)).await;
    assert_eq!(forbidden.status, StatusCode::FORBIDDEN);
    assert!(
        forbidden.text.contains("administrator"),
        "{}",
        forbidden.text
    );
    assert_eq!(
        post_json(
            &server,
            USERS_PATH,
            json!({"username": "sneaky", "first_name": "S", "last_name": "N"}),
            Some(&token),
        )
        .await
        .status,
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn an_admin_creates_a_user_with_a_one_time_password() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let token = admin(&server).await;

    let created = post_json(
        &server,
        USERS_PATH,
        json!({"username": " New.User ", "first_name": "New", "last_name": "Person"}),
        Some(&token),
    )
    .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text);
    let body = created.json();
    assert_eq!(body["user"]["username"], "new.user");
    assert_eq!(body["user"]["is_admin"], false);
    assert_eq!(body["user"]["must_change"], true);
    assert_eq!(body["user"]["has_password"], true);
    let one_time = body["password"].as_str().expect("a password").to_owned();
    assert!(one_time.chars().count() >= 12, "{one_time}");

    // The account signs in with the one-time password and must change it.
    let user_token = sign_in(&server, "new.user", &one_time).await;
    assert_eq!(
        get_json(&server, ME_PATH, Some(&user_token)).await.json()["must_change"],
        true
    );

    // A duplicate username is a conflict, not a second account.
    let duplicate = post_json(
        &server,
        USERS_PATH,
        json!({"username": "new.user", "first_name": "New", "last_name": "Person"}),
        Some(&token),
    )
    .await;
    assert_eq!(duplicate.status, StatusCode::CONFLICT);

    // A username outside the rule is refused with the rule in the message.
    let invalid = post_json(
        &server,
        USERS_PATH,
        json!({"username": "New User", "first_name": "New", "last_name": "Person"}),
        Some(&token),
    )
    .await;
    assert_eq!(invalid.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(invalid.text.contains("2-32"), "{}", invalid.text);

    // The list shows both, without any password.
    let list = get_json(&server, USERS_PATH, Some(&token)).await;
    assert_eq!(list.status, StatusCode::OK);
    let users = list.json();
    assert_eq!(users.as_array().expect("an array").len(), 2);
    assert!(!list.text.contains(&one_time), "no password in the list");
}

#[tokio::test]
async fn the_last_admin_cannot_be_disabled_or_demoted() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let token = admin(&server).await;
    let me = get_json(&server, ME_PATH, Some(&token)).await.json();
    let id = me["id"].as_str().expect("an id").to_owned();
    let path = format!("/api/admin/users/{id}");

    let disabled = patch_json(&server, &path, json!({"disabled": true}), Some(&token)).await;
    assert_eq!(disabled.status, StatusCode::CONFLICT, "{}", disabled.text);
    assert!(
        disabled.text.contains("last enabled admin"),
        "{}",
        disabled.text
    );

    let demoted = patch_json(&server, &path, json!({"is_admin": false}), Some(&token)).await;
    assert_eq!(demoted.status, StatusCode::CONFLICT, "{}", demoted.text);

    // Renaming yourself is fine; nothing about the admin flag changes.
    let renamed = patch_json(&server, &path, json!({"first_name": "Root"}), Some(&token)).await;
    assert_eq!(renamed.status, StatusCode::OK, "{}", renamed.text);
    assert_eq!(renamed.json()["first_name"], "Root");
    assert_eq!(renamed.json()["is_admin"], true);
}

#[tokio::test]
async fn a_second_admin_allows_the_first_one_to_be_demoted() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let token = admin(&server).await;
    let me = get_json(&server, ME_PATH, Some(&token)).await.json();
    let id = me["id"].as_str().expect("an id").to_owned();
    create_user(&server.state, "admin2", PASSWORD, true).await;

    let response = patch_json(
        &server,
        &format!("/api/admin/users/{id}"),
        json!({"is_admin": false}),
        Some(&token),
    )
    .await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text);
    assert_eq!(response.json()["is_admin"], false);
    // The second admin is now the last one and protected. The demoted caller
    // is not an admin any more, so ask as the new one.
    let second_token = sign_in(&server, "admin2", PASSWORD).await;
    let second = get_json(&server, USERS_PATH, Some(&second_token))
        .await
        .json();
    let second_id = second
        .as_array()
        .expect("an array")
        .iter()
        .find(|user| user["username"] == "admin2")
        .and_then(|user| user["id"].as_str())
        .expect("admin2");
    assert_eq!(
        patch_json(
            &server,
            &format!("/api/admin/users/{second_id}"),
            json!({"disabled": true}),
            Some(&second_token),
        )
        .await
        .status,
        StatusCode::CONFLICT
    );
}

#[tokio::test]
async fn disabling_a_user_ends_their_sessions_and_tokens() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let token = admin(&server).await;
    let user = create_user(&server.state, "tae", PASSWORD, false).await;
    let user_token = sign_in(&server, "tae", PASSWORD).await;
    let (id, api_token) = create_api_token(&server, &user_token).await;
    assert_eq!(
        get_json(&server, ME_PATH, Some(&user_token)).await.status,
        StatusCode::OK
    );

    let response = patch_json(
        &server,
        &format!("/api/admin/users/{}", user.id),
        json!({"disabled": true}),
        Some(&token),
    )
    .await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text);
    assert_eq!(response.json()["disabled"], true);
    assert_token_unauthorized(&server, &api_token).await;
    let revoked: bool =
        sqlx::query_scalar("select revoked_at is not null from api_tokens where id = $1")
            .bind(id)
            .fetch_one(server.pool())
            .await
            .expect("token");
    assert!(revoked);
    assert_eq!(
        get_json(&server, ME_PATH, Some(&user_token)).await.status,
        StatusCode::UNAUTHORIZED,
        "the disabled user's session is gone"
    );
    assert_eq!(
        post_json(
            &server,
            LOGIN_PATH,
            json!({"username": "tae", "password": PASSWORD}),
            None,
        )
        .await
        .status,
        StatusCode::FORBIDDEN,
        "and they cannot sign in again"
    );
}

#[tokio::test]
async fn an_admin_reset_returns_a_new_password_and_ends_sessions_and_tokens() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let token = admin(&server).await;
    let user = create_user(&server.state, "tae", PASSWORD, false).await;
    let user_token = sign_in(&server, "tae", PASSWORD).await;
    let (_, api_token) = create_api_token(&server, &user_token).await;

    let reset = post_json(
        &server,
        &format!("/api/admin/users/{}/password", user.id),
        json!({}),
        Some(&token),
    )
    .await;
    assert_eq!(reset.status, StatusCode::OK, "{}", reset.text);
    assert_token_unauthorized(&server, &api_token).await;
    let new_password = reset.json()["password"]
        .as_str()
        .expect("a new password")
        .to_owned();
    assert_ne!(new_password, PASSWORD);
    assert_eq!(
        get_json(&server, ME_PATH, Some(&user_token)).await.status,
        StatusCode::UNAUTHORIZED,
        "the reset ends the user's sessions"
    );
    assert_eq!(
        post_json(
            &server,
            LOGIN_PATH,
            json!({"username": "tae", "password": PASSWORD}),
            None,
        )
        .await
        .status,
        StatusCode::UNAUTHORIZED,
        "the old password no longer works"
    );
    let fresh = sign_in(&server, "tae", &new_password).await;
    assert_eq!(
        get_json(&server, ME_PATH, Some(&fresh)).await.json()["must_change"],
        true
    );

    // A missing user is a 404, not a 500.
    assert_eq!(
        post_json(
            &server,
            &format!("/api/admin/users/{}/password", Uuid::now_v7()),
            json!({}),
            Some(&token),
        )
        .await
        .status,
        StatusCode::NOT_FOUND
    );
    // An empty patch changes nothing.
    assert_eq!(
        patch_json(
            &server,
            &format!("/api/admin/users/{}", user.id),
            json!({}),
            Some(&token),
        )
        .await
        .status,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn the_bootstrap_admin_is_created_once_and_its_password_signs_in() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let first = super::bootstrap_admin(server.pool(), Some(" First.Admin "))
        .await
        .expect("bootstrap")
        .expect("an admin");
    assert_eq!(first.username, "first.admin");
    let token = sign_in(&server, "first.admin", first.password.expose()).await;
    let me = get_json(&server, ME_PATH, Some(&token)).await.json();
    assert_eq!(me["is_admin"], true);
    assert_eq!(me["must_change"], true);

    // A second start (the variable still set) creates nobody and shows no
    // password.
    assert!(
        super::bootstrap_admin(server.pool(), Some("other"))
            .await
            .expect("second start")
            .is_none()
    );
    // Without the variable nothing happens either.
    assert!(
        super::bootstrap_admin(server.pool(), None)
            .await
            .expect("no variable")
            .is_none()
    );
    // An invalid username is refused with the rule.
    let bad = super::bootstrap_admin(server.pool(), Some("Bad Name")).await;
    assert!(bad.is_err(), "an invalid username is an error");
}
