//! Tests for personal API token creation, listing, revocation and bearer restrictions.

use super::*;
use crate::auth::test_support::{TestServer, create_user, get_json, post_json, request, sign_in};
use crate::auth::tests::{PASSWORD, assert_token_unauthorized, bearer, create_api_token};
use axum::http::Method;
use serde_json::json;
use std::time::Duration;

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

/// The body of a mint request.
fn mint_body(name: &str) -> serde_json::Value {
    json!({"name": name, "expires_in_days": 7})
}

/// Seeds an enrolled owner: an active TOTP secret behind
/// `users.totp_secret_id`. Migration 0017 requires `totp_last_used_step` to
/// pair with the secret. The enrolment API lands with #591/#592, so the rows
/// are seeded directly.
async fn enrol_owner(server: &TestServer, user_id: Uuid) {
    let secret: Uuid = sqlx::query_scalar(
        "insert into secrets (purpose, key_id, nonce, ciphertext) \
         values ('totp', 'test', repeat('a', 24)::bytea, repeat('b', 32)::bytea) \
         returning id",
    )
    .fetch_one(server.pool())
    .await
    .expect("a TOTP secret");
    sqlx::query("update users set totp_secret_id = $2, totp_last_used_step = 0 where id = $1")
        .bind(user_id)
        .bind(secret)
        .execute(server.pool())
        .await
        .expect("activate the factor");
}

/// Seeds one session row directly. The OIDC sign-in flow needs a real IdP
/// (epic #87), so the tests seed what the schema allows: `method` is a
/// `login_method` value, `oidc` rows carry an `identity_id` (the 0001 check)
/// and only `password` rows may carry `totp_verified_at` (the 0017 check).
/// The test sends `token` as the cookie; the row stores its hash.
async fn seed_session(
    server: &TestServer,
    user_id: Uuid,
    token: &str,
    method: &str,
    identity_id: Option<Uuid>,
    verified: bool,
) {
    sqlx::query(
        "insert into sessions (token_hash, user_id, method, identity_id, expires_at, totp_verified_at) \
         values ($1, $2, $3::login_method, $4, now() + interval '1 hour', $5)",
    )
    .bind(session::token_hash(token))
    .bind(user_id)
    .bind(method)
    .bind(identity_id)
    .bind(verified.then(OffsetDateTime::now_utc))
    .execute(server.pool())
    .await
    .expect("seed a session");
}

/// Seeds an identity provider and one identity linked to `user_id`; returns
/// the identity's id. The OIDC callback resumes exactly such a link, so a
/// session seeded on it behaves like a real linked sign-in.
async fn oidc_link(server: &TestServer, user_id: Uuid, tag: &str) -> Uuid {
    sqlx::query_scalar(
        "with secret as (
             insert into secrets (purpose, key_id, nonce, ciphertext)
             values ('oidc', 'test', repeat('a', 24)::bytea, ''::bytea) returning id
         ), provider as (
             insert into identity_providers (name, issuer_url, client_id, client_secret_id)
             select $2, format('https://%s.example.com', $3), 'test', id from secret returning id
         )
         insert into user_identities (user_id, provider_id, subject)
         select $1, id, concat('subject-', $2) from provider returning id",
    )
    .bind(user_id)
    .bind(format!("test-{tag}"))
    .bind(tag)
    .fetch_one(server.pool())
    .await
    .expect("an OIDC identity fixture")
}

/// #596 (AUTH-05/AUTH-06): minting for an enrolled owner needs an
/// authenticator-verified password session. A linked-OIDC session and a
/// recovery-code session each get a 403 that reveals nothing about the
/// credential state; a verified-password session mints and its bearer works
/// on an ordinary scoped route; an unenrolled owner's OIDC-only session
/// keeps the #560 behaviour. The OIDC login flow itself is not gated by this
/// issue (epic #87): the callback's linked-identity path is untouched.
#[tokio::test]
async fn oidc_and_token_boundaries() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let enrolled = create_user(&server.state, "enrolled", PASSWORD, false).await;
    enrol_owner(&server, enrolled.id).await;
    let plain = create_user(&server.state, "plain", PASSWORD, false).await;
    let enrolled_identity = oidc_link(&server, enrolled.id, "enrolled").await;
    let plain_identity = oidc_link(&server, plain.id, "plain").await;

    // The enrolled owner's linked-OIDC session cannot mint...
    seed_session(
        &server,
        enrolled.id,
        "enrolled-oidc",
        "oidc",
        Some(enrolled_identity),
        false,
    )
    .await;
    let denied = post_json(
        &server,
        TOKENS_PATH,
        mint_body("oidc-mint"),
        Some("enrolled-oidc"),
    )
    .await;
    assert_eq!(denied.status, StatusCode::FORBIDDEN);
    // ...nor can a recovery-code session (password method, no authenticator
    // proof: `totp_verified_at` is only set at enrolment confirmation or
    // OTP sign-in).
    seed_session(
        &server,
        enrolled.id,
        "enrolled-recovery",
        "password",
        None,
        false,
    )
    .await;
    let recovery = post_json(
        &server,
        TOKENS_PATH,
        mint_body("recovery-mint"),
        Some("enrolled-recovery"),
    )
    .await;
    assert_eq!(recovery.status, StatusCode::FORBIDDEN);
    // The 403 body is the requirement only: one fixed message, never the
    // owner's credential state.
    for response in [&denied, &recovery] {
        let body = response.json();
        assert_eq!(
            body,
            json!({"error": "this action needs an authenticator-verified session"})
        );
        assert_eq!(body.as_object().expect("an object").len(), 1);
    }

    // A verified-password session mints, and the bearer works on an
    // ordinary scoped route.
    seed_session(
        &server,
        enrolled.id,
        "enrolled-verified",
        "password",
        None,
        true,
    )
    .await;
    let minted = post_json(
        &server,
        TOKENS_PATH,
        mint_body("scripts"),
        Some("enrolled-verified"),
    )
    .await;
    assert_eq!(minted.status, StatusCode::CREATED, "{}", minted.text);
    let token = minted.json()["token"]
        .as_str()
        .expect("the token")
        .to_owned();
    let project = nephos_store::projects::create_project(
        server.pool(),
        "enrolled-project",
        None,
        enrolled.id,
        None,
    )
    .await
    .expect("a project");
    assert_eq!(
        bearer(
            &server,
            Method::GET,
            &format!("/api/projects/{}", project.id),
            None,
            &token
        )
        .await
        .status,
        StatusCode::OK
    );

    // An unenrolled owner's OIDC-only session keeps the #560 behaviour: it
    // mints as before.
    seed_session(
        &server,
        plain.id,
        "plain-oidc",
        "oidc",
        Some(plain_identity),
        false,
    )
    .await;
    let allowed = post_json(
        &server,
        TOKENS_PATH,
        mint_body("plain-mint"),
        Some("plain-oidc"),
    )
    .await;
    assert_eq!(allowed.status, StatusCode::CREATED, "{}", allowed.text);
}

/// #596: the proof check runs under the per-user lock, so a state change
/// committed while a mint waits is reflected: an enrolment activation that
/// leaves the waiting session unproven rejects the mint and leaves no stale
/// token, while one that also verifies the session lets it proceed.
/// Unenrolled and OIDC-only sessions keep the #560 behaviour, listing and
/// revocation included.
#[tokio::test]
async fn token_mint_rechecks_enrolment_under_lock() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    for verified_during_wait in [false, true] {
        let user = create_user(
            &server.state,
            if verified_during_wait {
                "activating"
            } else {
                "blocked"
            },
            PASSWORD,
            false,
        )
        .await;
        // A password session without proof: signed in before any enrolment.
        let cookie = if verified_during_wait {
            "racer-verified"
        } else {
            "racer-blocked"
        };
        seed_session(&server, user.id, cookie, "password", None, false).await;
        let session_hash = session::token_hash(cookie);
        let token_hash = vec![if verified_during_wait { 2 } else { 1 }; session::TOKEN_BYTES];
        let user_id = user.id;
        let pool = server.pool().clone();
        let mut gate = pool.begin().await.expect("gate transaction");
        sqlx::query("select id from users where id = $1 for no key update")
            .bind(user_id)
            .execute(&mut *gate)
            .await
            .expect("hold the user lock");
        let mint_pool = pool.clone();
        let mint_hash = session_hash.clone();
        let mint = tokio::spawn(async move {
            users::create_api_token(&mint_pool, user_id, &mint_hash, "racy", &token_hash, 7).await
        });
        // Wait until the mint queues on the user lock...
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let waiting: i64 = sqlx::query_scalar(
                    "select count(*) from pg_stat_activity \
                     where datname = current_database() and wait_event_type = 'Lock'",
                )
                .fetch_one(&pool)
                .await
                .expect("count lock waiters");
                if waiting >= 1 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the mint reached the user lock");
        // ...then run the enrolment activation inside the gate transaction,
        // so it commits before the mint can take the lock. Without the extra
        // verification the owner enrolled from another session; with it, the
        // confirmation also verified the waiting session (migration 0017).
        let secret: Uuid = sqlx::query_scalar(
            "insert into secrets (purpose, key_id, nonce, ciphertext) \
             values ('totp', 'test', repeat('a', 24)::bytea, repeat('b', 32)::bytea) \
             returning id",
        )
        .fetch_one(&mut *gate)
        .await
        .expect("a TOTP secret");
        sqlx::query("update users set totp_secret_id = $2, totp_last_used_step = 0 where id = $1")
            .bind(user_id)
            .bind(secret)
            .execute(&mut *gate)
            .await
            .expect("activate the factor");
        if verified_during_wait {
            sqlx::query("update sessions set totp_verified_at = now() where token_hash = $1")
                .bind(&session_hash)
                .execute(&mut *gate)
                .await
                .expect("verify the session");
        }
        gate.commit().await.expect("release the lock");
        let outcome = mint.await.expect("the mint task");
        let rows: i64 = sqlx::query_scalar("select count(*) from api_tokens where user_id = $1")
            .bind(user_id)
            .fetch_one(server.pool())
            .await
            .expect("count tokens");
        if verified_during_wait {
            // The post-lock state carries the proof: the mint proceeds.
            assert!(
                matches!(outcome, Ok(Some(_))),
                "the mint must see the verified session"
            );
            assert_eq!(rows, 1);
        } else {
            // The post-lock state is enrolled without proof: the queued mint
            // is rejected and no stale token survives.
            assert!(
                matches!(outcome, Err(users::Error::TotpProofRequired)),
                "the mint must see the enrolled state"
            );
            assert_eq!(rows, 0);
        }
    }
    // An unenrolled owner's OIDC-only session keeps the #560 behaviour,
    // including listing and revocation.
    let plain = create_user(&server.state, "plain", PASSWORD, false).await;
    let identity = oidc_link(&server, plain.id, "plain").await;
    seed_session(
        &server,
        plain.id,
        "plain-oidc",
        "oidc",
        Some(identity),
        false,
    )
    .await;
    let minted = post_json(&server, TOKENS_PATH, mint_body("plain"), Some("plain-oidc")).await;
    assert_eq!(minted.status, StatusCode::CREATED, "{}", minted.text);
    let id: Uuid = minted.json()["id"]
        .as_str()
        .expect("id")
        .parse()
        .expect("a UUID");
    let listed = get_json(&server, TOKENS_PATH, Some("plain-oidc")).await;
    assert_eq!(listed.status, StatusCode::OK);
    assert_eq!(listed.json()[0]["id"], id.to_string());
    let revoked = server
        .send(request(
            Method::DELETE,
            &format!("{TOKENS_PATH}/{id}"),
            None,
            Some("plain-oidc"),
        ))
        .await;
    assert_eq!(revoked.status, StatusCode::NO_CONTENT);
    let token = minted.json()["token"].as_str().expect("token").to_owned();
    assert_token_unauthorized(&server, &token).await;
}
