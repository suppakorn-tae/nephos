//! Tests for the admin agent routes: list hosts and enrolment tokens.
//!
//! Each test starts its own server over a fresh database and returns early when
//! no test PostgreSQL is reachable (the harness prints why).

use axum::http::{Method, StatusCode};
use nephos_store::users::{self, NewUser};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use sqlx;
use time::OffsetDateTime;

use super::super::test_support::{Server, enrol_body, session_cookie};
use super::super::tests::report_body;
use super::super::{CONFIG_PATH, ENROL_PATH, REPORT_PATH};
use super::{HOSTS_PATH, RESET_PATH, TOKENS_PATH};
use crate::auth::{LOGIN_PATH, hash};
use uuid::Uuid;

const PASSWORD: &str = "correct horse battery";

async fn create_user(pool: &sqlx::PgPool, username: &str, is_admin: bool) -> users::User {
    let password_hash = hash(PASSWORD).expect("hash a password");
    users::create(
        pool,
        None,
        &NewUser {
            username: username.to_owned(),
            first_name: "Test".to_owned(),
            last_name: "Person".to_owned(),
            email: Some(format!("{username}@example.com")),
            is_admin,
            password_hash: Some(password_hash),
            must_change: false,
        },
    )
    .await
    .expect("create user")
}

async fn create_admin_user(pool: &sqlx::PgPool) -> users::User {
    create_user(pool, "admin", true).await
}

async fn sign_in(server: &Server, username: &str) -> String {
    let (status, headers, _) = server
        .response(
            Method::POST,
            LOGIN_PATH,
            None,
            None,
            Some(json!({ "username": username, "password": PASSWORD })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "sign in failed");
    session_cookie(&headers).expect("a session cookie")
}

async fn admin_cookie(server: &Server) -> String {
    create_admin_user(&server.pool).await;
    sign_in(server, "admin").await
}

#[tokio::test]
async fn non_admin_gets_403_on_both_routes() {
    let Some(server) = Server::start(true).await else {
        return;
    };
    create_user(&server.pool, "tae", false).await;
    let token = sign_in(&server, "tae").await;

    // Signed out -> 401.
    let (status, _) = server.call(Method::GET, HOSTS_PATH, None, None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _) = server
        .call(Method::POST, TOKENS_PATH, None, None, None)
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Signed in as a non-administrator -> 403.
    let (status, _) = server
        .call(Method::GET, HOSTS_PATH, None, Some(&token), None)
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = server
        .call(Method::POST, TOKENS_PATH, None, Some(&token), None)
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn list_hosts_shows_enrolled_flag_without_fingerprint() {
    let Some(server) = Server::start(true).await else {
        return;
    };
    server.add_host("node-1").await;
    sqlx::query("update hosts set agent_cert_fingerprint = $1 where name = $2")
        .bind("fp-node-1")
        .bind("node-1")
        .execute(&server.pool)
        .await
        .unwrap();
    server.add_host("node-2").await;

    let _cookie = admin_cookie(&server).await;

    let (status, body) = server
        .call(Method::GET, HOSTS_PATH, None, Some(&_cookie), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let hosts: Vec<Value> = body.as_array().expect("an array").clone();
    assert_eq!(hosts.len(), 2);

    // Ordered by name; enrolled reflects whether the fingerprint is set.
    let by_name: Vec<(&str, bool)> = hosts
        .iter()
        .map(|h| {
            (
                h["name"].as_str().expect("a name"),
                h["enrolled"].as_bool().expect("a bool"),
            )
        })
        .collect();
    assert_eq!(by_name, vec![("node-1", true), ("node-2", false)]);

    // The certificate fingerprint itself is never returned.
    for host in &hosts {
        assert!(host.get("agent_cert_fingerprint").is_none());
    }
}

#[tokio::test]
async fn list_hosts_returns_the_agent_version() {
    let Some(server) = Server::start(true).await else {
        return;
    };
    let host = server.add_host("node-1").await;
    sqlx::query("update hosts set agent_cert_fingerprint = 'fp-node-1' where id = $1")
        .bind(host)
        .execute(&server.pool)
        .await
        .unwrap();
    let cookie = admin_cookie(&server).await;
    let (status, hosts) = server
        .call(Method::GET, HOSTS_PATH, None, Some(&cookie), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{hosts}");
    assert_eq!(hosts[0].get("agent_version"), Some(&Value::Null));

    let mut report = report_body(host, 1, None);
    report["agent_version"] = json!("0.3.1");
    let (status, body) = server
        .call(
            Method::POST,
            REPORT_PATH,
            Some("fp-node-1"),
            None,
            Some(report),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");

    let (status, hosts) = server
        .call(Method::GET, HOSTS_PATH, None, Some(&cookie), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{hosts}");
    assert_eq!(hosts[0]["id"], host.to_string());
    assert_eq!(hosts[0]["agent_version"], "0.3.1");
}

#[tokio::test]
async fn token_is_43_chars_and_its_hash_is_stored_with_15_minute_expiry() {
    let Some(server) = Server::start(true).await else {
        return;
    };
    let admin = create_admin_user(&server.pool).await;
    let cookie = sign_in(&server, "admin").await;

    let (status, body) = server
        .call(Method::POST, TOKENS_PATH, None, Some(&cookie), None)
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let plain = body["token"].as_str().expect("a token");
    assert_eq!(
        plain.len(),
        43,
        "32 random bytes base64url without padding is 43 chars"
    );
    assert!(!plain.contains('='), "no base64 padding");

    // Only the SHA-256 is stored; the plaintext is never logged or echoed again.
    let stored: Vec<u8> =
        sqlx::query_scalar("select token_hash from agent_enrolment_tokens where created_by = $1")
            .bind(admin.id)
            .fetch_one(&server.pool)
            .await
            .unwrap();
    assert_eq!(stored, Sha256::digest(plain.as_bytes()).to_vec());
    assert_eq!(stored.len(), 32);

    // Expires 15 minutes after creation.
    let expires_at: OffsetDateTime =
        sqlx::query_scalar("select expires_at from agent_enrolment_tokens where created_by = $1")
            .bind(admin.id)
            .fetch_one(&server.pool)
            .await
            .unwrap();
    let now = OffsetDateTime::now_utc();
    let minutes = (expires_at - now).whole_minutes();
    assert!(
        (14..=16).contains(&minutes),
        "expected ~15 minute expiry, got {minutes} minutes"
    );
}

#[tokio::test]
async fn created_token_enrols_a_host() {
    let Some(server) = Server::start(true).await else {
        return;
    };
    let host_id = server.add_host("node-1").await;
    let cookie = admin_cookie(&server).await;

    let (status, body) = server
        .call(Method::POST, TOKENS_PATH, None, Some(&cookie), None)
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let plain = body["token"].as_str().expect("a token");

    // Redeeming the token enrols the host, matched by hostname + pve_node.
    let (status, enrol) = server
        .call(
            Method::POST,
            ENROL_PATH,
            None,
            None,
            Some(enrol_body(plain, "node-1")),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{enrol}");
    assert_eq!(enrol["host_id"], host_id.to_string());

    let fingerprint: Option<String> =
        sqlx::query_scalar("select agent_cert_fingerprint from hosts where id = $1")
            .bind(host_id)
            .fetch_one(&server.pool)
            .await
            .unwrap();
    assert_eq!(fingerprint.as_deref(), Some("fp-node-1"));
}

#[tokio::test]
async fn reset_clears_fingerprint_and_lets_the_host_enrol_again() {
    let Some(server) = Server::start(true).await else {
        return;
    };
    let host_id = server.add_host("node-1").await;
    let cookie = admin_cookie(&server).await;

    // Enrol the host: it now has a certificate fingerprint.
    let (status, body) = server
        .call(Method::POST, TOKENS_PATH, None, Some(&cookie), None)
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let token = body["token"].as_str().expect("a token");
    let (status, _) = server
        .call(
            Method::POST,
            ENROL_PATH,
            None,
            None,
            Some(enrol_body(token, "node-1")),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let fingerprint: Option<String> =
        sqlx::query_scalar("select agent_cert_fingerprint from hosts where id = $1")
            .bind(host_id)
            .fetch_one(&server.pool)
            .await
            .unwrap();
    assert_eq!(fingerprint.as_deref(), Some("fp-node-1"));

    // Reset clears the fingerprint and the last-seen stamp.
    let reset_path = RESET_PATH.replace("{id}", &host_id.to_string());
    let (status, _) = server
        .call(Method::POST, &reset_path, None, Some(&cookie), None)
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let fingerprint: Option<String> =
        sqlx::query_scalar("select agent_cert_fingerprint from hosts where id = $1")
            .bind(host_id)
            .fetch_one(&server.pool)
            .await
            .unwrap();
    assert_eq!(fingerprint, None);

    // A fresh token enrols the host again.
    let (status, body) = server
        .call(Method::POST, TOKENS_PATH, None, Some(&cookie), None)
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let token = body["token"].as_str().expect("a token");
    let (status, _) = server
        .call(
            Method::POST,
            ENROL_PATH,
            None,
            None,
            Some(enrol_body(token, "node-1")),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let fingerprint: Option<String> =
        sqlx::query_scalar("select agent_cert_fingerprint from hosts where id = $1")
            .bind(host_id)
            .fetch_one(&server.pool)
            .await
            .unwrap();
    assert_eq!(fingerprint.as_deref(), Some("fp-node-1"));
}

#[tokio::test]
async fn old_certificate_is_refused_after_reset() {
    let Some(server) = Server::start(true).await else {
        return;
    };
    let host_id = server.add_host("node-1").await;
    let cookie = admin_cookie(&server).await;

    // Enrol the host.
    let (status, body) = server
        .call(Method::POST, TOKENS_PATH, None, Some(&cookie), None)
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let token = body["token"].as_str().expect("a token");
    let (status, _) = server
        .call(
            Method::POST,
            ENROL_PATH,
            None,
            None,
            Some(enrol_body(token, "node-1")),
        )
        .await;
    assert_eq!(status, StatusCode::OK);

    // Reset drops the fingerprint.
    let reset_path = RESET_PATH.replace("{id}", &host_id.to_string());
    let (status, _) = server
        .call(Method::POST, &reset_path, None, Some(&cookie), None)
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    // The old certificate fingerprint no longer matches any host -> 401.
    let (status, _) = server
        .call(Method::GET, CONFIG_PATH, Some("fp-node-1"), None, None)
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn reset_twice_is_204_both_times() {
    let Some(server) = Server::start(true).await else {
        return;
    };
    let host_id = server.add_host("node-1").await;
    let cookie = admin_cookie(&server).await;

    let reset_path = RESET_PATH.replace("{id}", &host_id.to_string());
    let (status, _) = server
        .call(Method::POST, &reset_path, None, Some(&cookie), None)
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    // Idempotent: resetting an already-reset host is still 204.
    let (status, _) = server
        .call(Method::POST, &reset_path, None, Some(&cookie), None)
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn reset_unknown_host_is_404() {
    let Some(server) = Server::start(true).await else {
        return;
    };
    let cookie = admin_cookie(&server).await;

    let (status, _) = server
        .call(
            Method::POST,
            &RESET_PATH.replace("{id}", &Uuid::nil().to_string()),
            None,
            Some(&cookie),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn reset_by_non_admin_is_403() {
    let Some(server) = Server::start(true).await else {
        return;
    };
    let host_id = server.add_host("node-1").await;
    create_user(&server.pool, "tae", false).await;
    let token = sign_in(&server, "tae").await;

    let reset_path = RESET_PATH.replace("{id}", &host_id.to_string());
    let (status, _) = server
        .call(Method::POST, &reset_path, None, Some(&token), None)
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}
