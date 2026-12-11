//! HTTP tests for the administrator TOTP reset (#598): the two
//! Done-when contracts — every boundary status, and the reset that clears
//! factor plus pending enrolment, ends the target's credentials, audits
//! exactly once (retry audited nothing again) while a password reset alone
//! keeps the factor (#589). Runs against a real test PostgreSQL; prints the
//! reason and returns when none is reachable.

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use nephos_store::users::{self, NewUser};
use nephos_store::{Database, TestDatabase, secrets::SecretStore};
use serde_json::json;
use tower::ServiceExt as _;
use uuid::Uuid;

use crate::AppState;
use crate::auth::test_support::create_user;
use crate::auth::tests::PASSWORD;
use crate::auth::{LOGIN_PATH, session, totp};

/// The test key file: one 32-byte key, enough to encrypt seeds in tests.
const TEST_KEYS: &[u8] = br#"{"version":1,"active_key_id":"test","keys":{"test":"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="}}"#;

/// The router under test over a fresh database with a secret store.
struct Server {
    app: Router,
    state: AppState,
    pool: sqlx::PgPool,
    _db: TestDatabase,
}

impl Server {
    /// Starts a router over a fresh database, or `None` when no test
    /// PostgreSQL is reachable.
    async fn start() -> Option<Self> {
        let db = TestDatabase::new().await.ok()?;
        let database = Database::connect(db.url()).await.ok()?;
        let pool = database.pool().clone();
        let mut state = AppState::new(database);
        state.secrets = Some(SecretStore::from_json(TEST_KEYS).expect("the test key file"));
        Some(Self {
            app: crate::router(state.clone()),
            state,
            pool,
            _db: db,
        })
    }

    /// Runs one request: cookies as `name=value` pairs, extra headers, and
    /// an optional raw body.
    async fn call(
        &self,
        method: Method,
        path: &str,
        cookies: &[(&str, &str)],
        headers: &[(header::HeaderName, String)],
        body: Option<&str>,
    ) -> (StatusCode, HeaderMap, String) {
        let mut builder = Request::builder().method(method).uri(path);
        for (name, value) in headers {
            builder = builder.header(name, value);
        }
        if !cookies.is_empty() {
            let pairs: Vec<String> = cookies
                .iter()
                .map(|(name, value)| format!("{name}={value}"))
                .collect();
            builder = builder.header(header::COOKIE, pairs.join("; "));
        }
        if body.is_some() {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
        }
        let response = self
            .app
            .clone()
            .oneshot(
                builder
                    .body(Body::from(body.unwrap_or_default().to_owned()))
                    .expect("build"),
            )
            .await
            .expect("the router answers");
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .expect("read the body");
        (
            status,
            headers,
            String::from_utf8_lossy(&bytes).into_owned(),
        )
    }

    /// Signs in through the real login route; returns the session token.
    async fn sign_in(&self, username: &str) -> String {
        let (status, headers, text) = self
            .call(
                Method::POST,
                LOGIN_PATH,
                &[],
                &[],
                Some(&json!({ "username": username, "password": PASSWORD }).to_string()),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{text}");
        headers
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .find_map(|pair| {
                let (key, rest) = pair.split_once('=')?;
                (key == session::COOKIE_NAME)
                    .then(|| rest.split(';').next().unwrap_or_default().to_owned())
            })
            .expect("a session cookie")
    }

    /// `POST /api/admin/users/{id}/totp/reset` with one cookie or bearer.
    async fn reset(
        &self,
        target: Uuid,
        cookies: &[(&str, &str)],
        headers: &[(header::HeaderName, String)],
    ) -> (StatusCode, HeaderMap, String) {
        let path = format!("/api/admin/users/{}/totp/reset", target);
        self.call(Method::POST, &path, cookies, headers, None).await
    }
}

/// A 20-byte seed for an enrolled user under test.
fn fixed_seed(tag: u8) -> [u8; 20] {
    [tag; 20]
}

/// Enrols `user` with `seed`: the encrypted secret row plus the user link.
/// Returns the secret id so the test can prove the row's fate later.
async fn enrol(server: &Server, user_id: Uuid, seed: &[u8; 20]) -> Uuid {
    let secrets = server.state.secrets().expect("the test secret store");
    let secret_id = secrets
        .put(&server.pool, "totp", seed)
        .await
        .expect("store the seed");
    sqlx::query("update users set totp_secret_id = $2, totp_last_used_step = 0 where id = $1")
        .bind(user_id)
        .bind(secret_id.as_uuid())
        .execute(&server.pool)
        .await
        .expect("link the seed");
    secret_id.as_uuid()
}

/// Seeds a pending enrolment for `user`: one more encrypted seed and the
/// `totp_enrolments` row that points at it. Returns the pending seed id.
async fn seed_pending_enrolment(server: &Server, user_id: Uuid) -> Uuid {
    let secrets = server.state.secrets().expect("the test secret store");
    let secret_id = secrets
        .put(&server.pool, "totp", &fixed_seed(9))
        .await
        .expect("store the pending seed");
    let mut session_hash = [0u8; 32];
    rand::fill(&mut session_hash[..]);
    sqlx::query(
        "insert into totp_enrolments (user_id, session_hash, secret_id, expires_at) \
         values ($1, $2, $3, now() + interval '1 hour')",
    )
    .bind(user_id)
    .bind(session_hash.as_slice())
    .bind(secret_id.as_uuid())
    .execute(&server.pool)
    .await
    .expect("seed the pending enrolment");
    secret_id.as_uuid()
}

/// Stores one recovery code's digest, the only form Nephos keeps (NFR-02).
async fn add_recovery_code(server: &Server, user_id: Uuid, display: &str) {
    let digest = totp::recovery_digest(display).expect("a valid recovery code");
    sqlx::query("insert into totp_recovery_codes (user_id, code_hash) values ($1, $2)")
        .bind(user_id)
        .bind(digest.as_slice())
        .execute(&server.pool)
        .await
        .expect("store the recovery digest");
}

/// Seeds a live, authenticator-verified session row for `user_id` and
/// returns the plain token whose hash is stored. An enrolled user's login
/// answers `202` until a factor is presented, so the reset tests seed the
/// target's session directly (the mint of its API token needs the proof).
async fn seed_session(server: &Server, user_id: Uuid) -> String {
    let (token, hash) = session::new_token();
    sqlx::query(
        "insert into sessions (token_hash, user_id, method, expires_at, totp_verified_at) \
         values ($1, $2, 'password', now() + interval '1 day', now())",
    )
    .bind(hash.as_slice())
    .bind(user_id)
    .execute(&server.pool)
    .await
    .expect("seed the session");
    token
}

/// Creates an account with no local password: an OIDC-only target.
async fn create_oidc_only_user(server: &Server, username: &str) -> Uuid {
    users::create(
        &server.pool,
        None,
        &NewUser {
            username: username.to_owned(),
            first_name: "OIDC".to_owned(),
            last_name: "Only".to_owned(),
            email: None,
            is_admin: false,
            password_hash: None,
            must_change: false,
        },
    )
    .await
    .expect("create the OIDC-only user")
    .id
}

/// Mints a personal API token for `user_id` from the session `token`.
async fn api_token(server: &Server, user_id: Uuid, token: &str) -> String {
    let mut bytes = [0u8; 32];
    rand::fill(&mut bytes[..]);
    let value = format!("nph_{}", URL_SAFE_NO_PAD.encode(bytes));
    users::create_api_token(
        &server.pool,
        user_id,
        &session::token_hash(token),
        "test",
        &session::token_hash(&value),
        30,
    )
    .await
    .expect("create the api token")
    .expect("a fresh name");
    value
}

/// One `auth.totp.reset` audit row for the actor/target pair, with the
/// fields the safety contract covers (NFR-02: ids and action only).
#[derive(Debug, sqlx::FromRow)]
struct AuditRow {
    actor_name: String,
    outcome: String,
    target_kind: String,
    detail_absent: bool,
}

/// Every `auth.totp.reset` audit row written for this actor/target pair.
async fn reset_audits(server: &Server, actor: Uuid, target: Uuid) -> Vec<AuditRow> {
    sqlx::query_as(
        "select actor_name, outcome, coalesce(target_kind, '') as target_kind, \
                detail is null as detail_absent \
         from audit_log \
         where action = 'auth.totp.reset' and actor_id = $1 and target_id = $2 \
         order by id",
    )
    .bind(actor)
    .bind(target)
    .fetch_all(&server.pool)
    .await
    .expect("read the audit rows")
}

/// Whether the encrypted secret row still exists.
async fn secret_exists(server: &Server, secret_id: Uuid) -> bool {
    let (count,): (i64,) = sqlx::query_as("select count(*) from secrets where id = $1")
        .bind(secret_id)
        .fetch_one(&server.pool)
        .await
        .expect("count the secret rows");
    count == 1
}

/// The admin session, created fresh: an administrator signed in through
/// the real login route.
async fn admin_session(server: &Server, username: &str) -> (Uuid, String) {
    let admin = create_user(&server.state, username, PASSWORD, true).await;
    let token = server.sign_in(username).await;
    (admin.id, token)
}

/// The boundaries of the route (Done when, contract 1): anonymous 401,
/// bearer/non-admin/self 403, unknown 404 and OIDC-only 409.
#[tokio::test]
async fn admin_totp_reset_boundaries() {
    let Some(server) = Server::start().await else {
        eprintln!("skipping: no test PostgreSQL reachable");
        return;
    };
    let (admin_id, admin_token) = admin_session(&server, "reset-admin").await;
    let target = create_user(&server.state, "reset-target", PASSWORD, false).await;

    // Anonymous: the Caller extractor answers 401 before anything else.
    let (status, _, text) = server.reset(target.id, &[], &[]).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{text}");

    // Bearer only: a live admin API token is still not a browser session.
    let token = api_token(&server, admin_id, &admin_token).await;
    let (status, _, text) = server
        .reset(
            target.id,
            &[],
            &[(header::AUTHORIZATION, format!("Bearer {token}"))],
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{text}");

    // A non-admin browser session: signed in, but not an administrator.
    create_user(&server.state, "plain-user", PASSWORD, false).await;
    let plain = server.sign_in("plain-user").await;
    let (status, _, text) = server
        .reset(target.id, &[(session::COOKIE_NAME, &plain)], &[])
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{text}");

    // Self-reset: the store refuses it before anything else — 403.
    let (status, _, text) = server
        .reset(admin_id, &[(session::COOKIE_NAME, &admin_token)], &[])
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{text}");

    // Unknown user id: 404, and nothing was audited for it.
    let unknown = Uuid::now_v7();
    let (status, _, text) = server
        .reset(unknown, &[(session::COOKIE_NAME, &admin_token)], &[])
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{text}");

    // OIDC-only target: no local factor to reset — 409.
    let oidc = create_oidc_only_user(&server, "oidc-only").await;
    let (status, _, text) = server
        .reset(oidc, &[(session::COOKIE_NAME, &admin_token)], &[])
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{text}");
    assert!(reset_audits(&server, admin_id, oidc).await.is_empty());
}

/// The reset contract (Done when, contract 2): a valid reset clears the
/// active factor AND the pending enrolment, ends every target session and
/// token and audits exactly one safe row; the retry is a 204 no-op that
/// audits and revokes nothing again; a password reset alone keeps the
/// factor (#589).
#[tokio::test]
async fn admin_totp_reset_revokes_and_audits() {
    let Some(server) = Server::start().await else {
        eprintln!("skipping: no test PostgreSQL reachable");
        return;
    };
    let (admin_id, admin_token) = admin_session(&server, "reset-admin").await;
    let admin_cookie = [(session::COOKIE_NAME, admin_token.as_str())];

    // The target: enrolled, mid-enrolment, with recovery codes, a live
    // session and a personal API token.
    let target = create_user(&server.state, "factor-user", PASSWORD, false).await;
    let active_seed = enrol(&server, target.id, &fixed_seed(7)).await;
    let pending_seed = seed_pending_enrolment(&server, target.id).await;
    add_recovery_code(&server, target.id, &totp::new_recovery_codes()[0]).await;
    let target_token = seed_session(&server, target.id).await;
    let target_api = api_token(&server, target.id, &target_token).await;
    let target_cookie = [(session::COOKIE_NAME, target_token.as_str())];

    // The valid reset: 204 with an empty body.
    let (status, _, text) = server.reset(target.id, &admin_cookie, &[]).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{text}");
    assert!(text.is_empty(), "a 204 carries no body: {text}");

    // The factor AND the pending enrolment are cleared, links and rows.
    let (secret_id, last_step): (Option<Uuid>, Option<i64>) =
        sqlx::query_as("select totp_secret_id, totp_last_used_step from users where id = $1")
            .bind(target.id)
            .fetch_one(&server.pool)
            .await
            .expect("read the target");
    assert!(secret_id.is_none(), "the active link is cleared");
    assert!(last_step.is_none(), "the replay step is cleared");
    assert!(!secret_exists(&server, active_seed).await);
    assert!(!secret_exists(&server, pending_seed).await);
    let (pending_rows,): (i64,) =
        sqlx::query_as("select count(*) from totp_enrolments where user_id = $1")
            .bind(target.id)
            .fetch_one(&server.pool)
            .await
            .expect("count the enrolments");
    assert_eq!(pending_rows, 0, "the pending enrolment is gone");
    let (recovery_rows,): (i64,) =
        sqlx::query_as("select count(*) from totp_recovery_codes where user_id = $1")
            .bind(target.id)
            .fetch_one(&server.pool)
            .await
            .expect("count the recovery codes");
    assert_eq!(recovery_rows, 0, "the recovery codes are gone");

    // Every target session ended and every target token revoked.
    let (sessions,): (i64,) = sqlx::query_as("select count(*) from sessions where user_id = $1")
        .bind(target.id)
        .fetch_one(&server.pool)
        .await
        .expect("count the sessions");
    assert_eq!(sessions, 0, "the target sessions ended");
    let (unrevoked,): (i64,) =
        sqlx::query_as("select count(*) from api_tokens where user_id = $1 and revoked_at is null")
            .bind(target.id)
            .fetch_one(&server.pool)
            .await
            .expect("count the tokens");
    assert_eq!(unrevoked, 0, "the target tokens revoked");
    let (revoked,): (bool,) = sqlx::query_as(
        "select revoked_at is not null from api_tokens \
         where user_id = $1 and token_hash = $2",
    )
    .bind(target.id)
    .bind(session::token_hash(&target_api))
    .fetch_one(&server.pool)
    .await
    .expect("read the token row");
    assert!(revoked, "the minted token revoked");
    let stale = server
        .call(Method::GET, "/api/auth/me", &target_cookie, &[], None)
        .await;
    assert_eq!(stale.0, StatusCode::UNAUTHORIZED, "{}", stale.2);

    // Exactly ONE safe audit row: actor and target ids, no credential
    // material (the detail stays NULL — NFR-02).
    let audits = reset_audits(&server, admin_id, target.id).await;
    assert_eq!(audits.len(), 1, "exactly one audit: {audits:?}");
    let audit = &audits[0];
    assert_eq!(audit.actor_name, "reset-admin");
    assert_eq!(audit.outcome, "ok");
    assert_eq!(audit.target_kind, "user");
    assert!(audit.detail_absent, "no credential material in the audit");

    // The retry: 204 again, NO second audit and NO further revocation.
    // The target signs in afresh first, so a revoked session would prove
    // the no-op wrongly ended credentials.
    let fresh = server.sign_in(&target.username).await;
    let (status, _, text) = server.reset(target.id, &admin_cookie, &[]).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{text}");
    let audits = reset_audits(&server, admin_id, target.id).await;
    assert_eq!(audits.len(), 1, "the retry audits nothing again");
    let me = server
        .call(
            Method::GET,
            "/api/auth/me",
            &[(session::COOKIE_NAME, &fresh)],
            &[],
            None,
        )
        .await;
    assert_eq!(me.0, StatusCode::OK, "the no-op revoked nothing: {}", me.2);

    // Password reset alone preserves the factor (#589): a second enrolled
    // user, reset through the admin password route, keeps seed, link,
    // step and recovery codes.
    let other = create_user(&server.state, "password-user", PASSWORD, false).await;
    let other_seed = enrol(&server, other.id, &fixed_seed(8)).await;
    add_recovery_code(&server, other.id, &totp::new_recovery_codes()[0]).await;
    let path = format!("/api/admin/users/{}/password", other.id);
    let (status, _, text) = server
        .call(Method::POST, &path, &admin_cookie, &[], None)
        .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let (secret_id, last_step): (Option<Uuid>, Option<i64>) =
        sqlx::query_as("select totp_secret_id, totp_last_used_step from users where id = $1")
            .bind(other.id)
            .fetch_one(&server.pool)
            .await
            .expect("read the user");
    assert_eq!(secret_id, Some(other_seed), "the factor survives");
    assert_eq!(last_step, Some(0), "the replay step survives");
    assert!(
        secret_exists(&server, other_seed).await,
        "the seed survives"
    );
    let (recovery_rows,): (i64,) =
        sqlx::query_as("select count(*) from totp_recovery_codes where user_id = $1")
            .bind(other.id)
            .fetch_one(&server.pool)
            .await
            .expect("count the recovery codes");
    assert_eq!(recovery_rows, 1, "the recovery codes survive");
}
