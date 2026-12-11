//! HTTP tests for the profile security TOTP routes (#599): the enrolment is
//! session-bound end to end, every wrong-credential boundary answers its
//! status, and activation serializes with credential issuance under the
//! per-user lock. Skips with a printed reason when no test PostgreSQL is up.

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use nephos_store::users::{self, NewUser};
use nephos_store::{Database, TestDatabase, secrets::SecretStore};
use serde_json::{Value, json};
use std::collections::HashSet;
use tower::ServiceExt as _;
use uuid::Uuid;

use crate::AppState;
use crate::auth::test_support::create_user;
use crate::auth::tests::PASSWORD;
use crate::auth::{LOGIN_PATH, session, totp};

/// The test key file: one 32-byte key, enough to encrypt seeds in tests.
const TEST_KEYS: &[u8] = br#"{"version":1,"active_key_id":"test","keys":{"test":"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="}}"#;
const NEW_PASSWORD: &str = "correct horse battery staple";

const STATUS: &str = "/api/profile/security/totp";
const ENROL: &str = "/api/profile/security/totp/enrol";
const CONFIRM: &str = "/api/profile/security/totp/confirm";
const DISABLE: &str = "/api/profile/security/totp/disable";

/// One request answer: status, headers and body text.
type Answer = (StatusCode, HeaderMap, String);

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

    /// Runs one request: cookies as pairs, extra headers, and an optional
    /// raw body.
    async fn call(
        &self,
        method: Method,
        path: &str,
        cookies: &[(&str, &str)],
        headers: &[(header::HeaderName, String)],
        body: Option<&str>,
    ) -> Answer {
        let mut builder = Request::builder().method(method).uri(path);
        for (name, value) in headers {
            builder = builder.header(name, value);
        }
        if !cookies.is_empty() {
            let pairs: Vec<String> = cookies.iter().map(|(n, v)| format!("{n}={v}")).collect();
            builder = builder.header(header::COOKIE, pairs.join("; "));
        }
        if body.is_some() {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
        }
        let request = builder
            .body(Body::from(body.unwrap_or_default().to_owned()))
            .expect("build");
        let response = self
            .app
            .clone()
            .oneshot(request)
            .await
            .expect("the router answers");
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = to_bytes(response.into_body(), 1 << 20)
            .await
            .expect("read the body");
        let text = String::from_utf8_lossy(&bytes).into_owned();
        (status, headers, text)
    }

    /// A POST with explicit cookies, headers and a JSON body.
    async fn post(
        &self,
        path: &str,
        cookies: &[(&str, &str)],
        headers: &[(header::HeaderName, String)],
        body: &Value,
    ) -> Answer {
        self.call(
            Method::POST,
            path,
            cookies,
            headers,
            Some(&body.to_string()),
        )
        .await
    }

    /// A POST of one JSON body with one session cookie.
    async fn post_cookie(&self, path: &str, token: &str, body: &Value) -> Answer {
        self.post(path, &[(session::COOKIE_NAME, token)], &[], body)
            .await
    }

    /// A POST of one raw body with one session cookie.
    async fn post_raw(&self, path: &str, token: &str, body: &str) -> Answer {
        self.call(
            Method::POST,
            path,
            &[(session::COOKIE_NAME, token)],
            &[],
            Some(body),
        )
        .await
    }

    /// A GET with one session cookie.
    async fn get_cookie(&self, path: &str, token: &str) -> Answer {
        self.call(
            Method::GET,
            path,
            &[(session::COOKIE_NAME, token)],
            &[],
            None,
        )
        .await
    }

    /// Signs in through the real login route; returns the session token.
    async fn sign_in(&self, username: &str) -> String {
        let body = json!({"username": username, "password": PASSWORD}).to_string();
        let answer = self
            .call(Method::POST, LOGIN_PATH, &[], &[], Some(&body))
            .await;
        assert_eq!(answer.0, StatusCode::OK, "{}", answer.2);
        cookie(&answer.1, session::COOKIE_NAME).expect("a session cookie")
    }
}

fn totp_code(seed: &[u8; 20]) -> String {
    totp_rs::Builder::new()
        .with_secret(totp_rs::Secret::from(*seed))
        .build_noncompliant()
        .generate_current()
        .to_string()
}

fn wrong_code(valid: &str) -> String {
    let last: u8 = valid.as_bytes()[5] - b'0';
    let replacement = if last == 1 { b'2' } else { b'1' };
    format!("{}{}", &valid[..5], replacement as char)
}

/// The 20-byte seed inside an `otpauth://` URI (unpadded Base32).
fn seed_from_uri(uri: &str) -> [u8; 20] {
    let secret = uri
        .split("secret=")
        .nth(1)
        .and_then(|r| r.split('&').next())
        .expect("a secret");
    let alphabet = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
    let mut bits = 0u32;
    let mut left = 0;
    let mut bytes = Vec::new();
    for b in secret.bytes() {
        let digit = alphabet
            .iter()
            .position(|&a| a == b)
            .expect("a base32 digit") as u32;
        bits = (bits << 5) | digit;
        left += 5;
        if left >= 8 {
            left -= 8;
            bytes.push((bits >> left) as u8);
        }
    }
    bytes.try_into().expect("a 20-byte seed")
}

fn is_display_code(code: &str) -> bool {
    let groups: Vec<&str> = code.split(' ').collect();
    groups.len() == 4
        && groups.iter().all(|group| {
            group.len() == 8
                && group
                    .bytes()
                    .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_lowercase())
        })
}

fn cookie_attrs(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .find_map(|pair| {
            let (key, rest) = pair.split_once('=')?;
            (key == name).then(|| rest.to_owned())
        })
}

fn cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    cookie_attrs(headers, name).map(|attrs| attrs.split(';').next().unwrap_or_default().to_owned())
}

fn no_store(headers: &HeaderMap) -> bool {
    headers
        .get(header::CACHE_CONTROL)
        .and_then(|v| v.to_str().ok())
        == Some("no-store")
}

fn parse_json(text: &str) -> Value {
    serde_json::from_str(text).expect("a JSON body")
}

fn uri_of(text: &str) -> String {
    parse_json(text)["otpauth_uri"]
        .as_str()
        .expect("the uri")
        .to_owned()
}

async fn enrol_api(server: &Server, token: &str, password: &str) -> (HeaderMap, String, [u8; 20]) {
    let (status, headers, text) = server
        .post_cookie(ENROL, token, &json!({"password": password}))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{text}");
    let seed = seed_from_uri(&uri_of(&text));
    (headers, text, seed)
}

async fn confirm_code(server: &Server, token: &str, code: String) -> Answer {
    server
        .post_cookie(CONFIRM, token, &json!({"code": code}))
        .await
}

async fn enrolment_row(server: &Server, user_id: Uuid) -> (Vec<u8>, Uuid) {
    sqlx::query_as("select session_hash, secret_id from totp_enrolments where user_id = $1")
        .bind(user_id)
        .fetch_one(&server.pool)
        .await
        .expect("the enrolment row")
}

async fn factor_link(server: &Server, user_id: Uuid) -> (Option<Uuid>, Option<i64>) {
    sqlx::query_as("select totp_secret_id, totp_last_used_step from users where id = $1")
        .bind(user_id)
        .fetch_one(&server.pool)
        .await
        .expect("the user row")
}

async fn unrevoked_tokens(server: &Server, user_id: Uuid) -> i64 {
    sqlx::query_scalar("select count(*) from api_tokens where user_id = $1 and revoked_at is null")
        .bind(user_id)
        .fetch_one(&server.pool)
        .await
        .expect("count the tokens")
}

/// One `auth.totp.disable` audit row (NFR-02: ids and action only).
#[derive(Debug, sqlx::FromRow)]
struct AuditRow {
    actor_name: String,
    outcome: String,
    target_kind: String,
    detail_absent: bool,
}

async fn disable_audits(server: &Server, user_id: Uuid) -> Vec<AuditRow> {
    sqlx::query_as(
        "select actor_name, outcome, coalesce(target_kind, '') as target_kind, \
                detail is null as detail_absent \
         from audit_log \
         where action = 'auth.totp.disable' and actor_id = $1 and target_id = $1 \
         order by id",
    )
    .bind(user_id)
    .fetch_all(&server.pool)
    .await
    .expect("read the audit rows")
}

async fn enrol_store(server: &Server, user_id: Uuid, seed: &[u8; 20]) -> Uuid {
    let secrets = server.state.secrets().expect("the test secret store");
    let secret_id = secrets
        .put(&server.pool, "totp", seed)
        .await
        .expect("the seed");
    sqlx::query("update users set totp_secret_id = $2, totp_last_used_step = 0 where id = $1")
        .bind(user_id)
        .bind(secret_id.as_uuid())
        .execute(&server.pool)
        .await
        .expect("link the seed");
    secret_id.as_uuid()
}

async fn seed_oidc_session(server: &Server, user_id: Uuid) -> String {
    let (token, hash) = session::new_token();
    sqlx::query("with secret as (insert into secrets (purpose, key_id, nonce, ciphertext) values ('oidc', 'test', repeat('a', 24)::bytea, ''::bytea) returning id), provider as (insert into identity_providers (name, issuer_url, client_id, client_secret_id) select $3, 'https://example.com/' || $3, 'test', id from secret returning id), ident as (insert into user_identities (user_id, provider_id, subject) select $2, id, 'test-subject' from provider returning id) insert into sessions (token_hash, user_id, method, identity_id, expires_at) select $1, $2, 'oidc', id, now() + interval '1 day' from ident")
        .bind(hash.as_slice())
        .bind(user_id)
        .bind(format!("oidc-{user_id}"))
        .execute(&server.pool)
        .await
        .expect("seed the oidc session");
    token
}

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

async fn api_token(server: &Server, user_id: Uuid, token: &str, name: &str) -> String {
    let mut bytes = [0u8; 32];
    rand::fill(&mut bytes[..]);
    let value = format!("nph_{}", URL_SAFE_NO_PAD.encode(bytes));
    let session_hash = session::token_hash(token);
    let value_hash = session::token_hash(&value);
    let created =
        users::create_api_token(&server.pool, user_id, &session_hash, name, &value_hash, 30).await;
    created
        .expect("create the api token")
        .expect("a fresh name");
    value
}

/// Waits until `expected` backends of this database wait on a lock.
async fn wait_for_locks(pool: &sqlx::PgPool, expected: i64) {
    tokio::time::timeout(std::time::Duration::from_secs(15), async {
        loop {
            let waiting: i64 = sqlx::query_scalar(
                "select count(*) from pg_stat_activity where datname = current_database() and wait_event_type = 'Lock'",
            )
            .fetch_one(pool)
            .await
            .expect("count lock waiters");
            if waiting >= expected {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the operations reached their locks");
}

/// Done when 1: the enrolment is bound to the session that started it. The
/// URI is shown once with `no-store`; a different session cannot confirm; a
/// restart replaces the pending seed; a password change invalidates it while
/// the session survives; the confirmation promotes the same seed row, saves
/// the accepted step, shows the ten recovery codes once and rotates the
/// session to a verified one (the old cookie dies).
#[tokio::test]
async fn enrol_is_session_bound() {
    let Some(server) = Server::start().await else {
        eprintln!("skipping: no test PostgreSQL reachable");
        return;
    };
    let user = create_user(&server.state, "bound-user", PASSWORD, false).await;
    let token = server.sign_in("bound-user").await;
    // The status route answers the two flags for a password session.
    let (status, _, text) = server.get_cookie(STATUS, &token).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_eq!(
        parse_json(&text),
        json!({"available": true, "enabled": false})
    );
    // The enrolment answers 201 with the URI once and `no-store`.
    let (headers, text, seed) = enrol_api(&server, &token, PASSWORD).await;
    assert!(no_store(&headers), "the URI answer is no-store");
    let body = parse_json(&text);
    assert_eq!(
        body.as_object().map(|o| o.len()),
        Some(2),
        "exactly the URI and the window"
    );
    assert_eq!(body.get("expires_in"), Some(&json!(600)));
    let uri = uri_of(&text);
    assert!(
        uri.starts_with("otpauth://totp/Nephos:bound-user?secret="),
        "{uri}"
    );
    let code = totp_code(&seed);
    // Before the confirmation nothing is linked: the pending seed sits in
    // `totp_enrolments`, bound to THIS session's hash.
    let (bound, pending) = enrolment_row(&server, user.id).await;
    assert_eq!(bound, session::token_hash(&token));
    let (linked, _) = factor_link(&server, user.id).await;
    assert!(linked.is_none(), "not linked before confirm");
    // A DIFFERENT session cannot confirm the enrolment.
    let other = server.sign_in("bound-user").await;
    let (status, _, text) = confirm_code(&server, &other, code).await;
    assert_eq!(status, StatusCode::CONFLICT, "{text}");
    // A restart REPLACES the pending seed with a different secret row.
    let (_, _, seed2) = enrol_api(&server, &token, PASSWORD).await;
    let (_, pending2) = enrolment_row(&server, user.id).await;
    assert_ne!(pending2, pending, "the restart replaced the seed");
    // An EXPIRED enrolment cannot confirm.
    sqlx::query(
        "update totp_enrolments set expires_at = now() - interval '1 minute' where user_id = $1",
    )
    .bind(user.id)
    .execute(&server.pool)
    .await
    .expect("backdate the enrolment");
    let (status, _, text) = confirm_code(&server, &token, totp_code(&seed2)).await;
    assert_eq!(status, StatusCode::CONFLICT, "{text}");
    // A password CHANGE invalidates the enrolment; the session survives.
    let (_, _, seed3) = enrol_api(&server, &token, PASSWORD).await;
    let (_, pending3) = enrolment_row(&server, user.id).await;
    let change = json!({"current": PASSWORD, "new": NEW_PASSWORD});
    let (status, _, text) = server
        .post_cookie("/api/auth/password", &token, &change)
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{text}");
    let (status, _, text) = server.get_cookie("/api/auth/me", &token).await;
    assert_eq!(status, StatusCode::OK, "the session survived: {text}");
    let (status, _, text) = confirm_code(&server, &token, totp_code(&seed3)).await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "the change cleared it: {text}"
    );
    // The confirmation: a fresh enrolment and a fresh code answer 200 once.
    let (_, _, seed4) = enrol_api(&server, &token, NEW_PASSWORD).await;
    let (_, pending4) = enrolment_row(&server, user.id).await;
    let (status, headers, text) = confirm_code(&server, &token, totp_code(&seed4)).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert!(no_store(&headers), "the recovery-code answer is no-store");
    let value = parse_json(&text)["recovery_codes"].clone();
    let codes: Vec<String> = serde_json::from_value(value).expect("the recovery codes");
    assert_eq!(codes.len(), 10, "ten independent codes");
    assert!(codes.iter().all(|code| is_display_code(code)), "{codes:?}");
    let unique: HashSet<&String> = codes.iter().collect();
    assert_eq!(unique.len(), 10, "every code is distinct");
    let rotated = cookie(&headers, session::COOKIE_NAME).expect("the rotated cookie");
    assert_ne!(rotated, token, "the session rotated");
    let attrs = cookie_attrs(&headers, session::COOKIE_NAME).expect("the cookie");
    assert!(
        attrs.contains("HttpOnly")
            && attrs.contains("Secure")
            && attrs.contains("SameSite=Strict")
            && attrs.contains("Path=/"),
        "{attrs}"
    );
    // The old cookie is dead, the rotated one works and reports the factor.
    let (status, _, _) = server.get_cookie("/api/auth/me", &token).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _, _) = server.get_cookie("/api/auth/me", &rotated).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, text) = server.get_cookie(STATUS, &rotated).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_eq!(
        parse_json(&text),
        json!({"available": true, "enabled": true})
    );
    // The store: the SAME row promoted, the step saved, the enrolment gone,
    // the ten digests stored and the seed encrypted.
    let (secret, step) = factor_link(&server, user.id).await;
    assert_eq!(secret, Some(pending4), "the pending row was promoted");
    assert!(step.unwrap_or_default() > 0, "the accepted step is saved");
    let enrolments: (i64,) =
        sqlx::query_as("select count(*) from totp_enrolments where user_id = $1")
            .bind(user.id)
            .fetch_one(&server.pool)
            .await
            .expect("count");
    assert_eq!(enrolments.0, 0);
    let mut stored_hashes: Vec<Vec<u8>> = sqlx::query_scalar(
        "select code_hash from totp_recovery_codes where user_id = $1 order by code_hash",
    )
    .bind(user.id)
    .fetch_all(&server.pool)
    .await
    .expect("read the digests");
    let mut expected: Vec<Vec<u8>> = codes
        .iter()
        .map(|code| totp::recovery_digest(code).expect("a valid recovery code"))
        .collect();
    stored_hashes.sort();
    expected.sort();
    assert_eq!(stored_hashes, expected, "the digests match the codes");
    assert!(
        stored_hashes
            .iter()
            .all(|hash| hash.len() == nephos_store::users::totp::DIGEST_LEN)
    );
    let ciphertext: Vec<u8> = sqlx::query_scalar("select ciphertext from secrets where id = $1")
        .bind(pending4)
        .fetch_one(&server.pool)
        .await
        .expect("read the ciphertext");
    assert!(
        !ciphertext
            .windows(seed4.len())
            .any(|window| window == &seed4[..]),
        "the seed is stored encrypted"
    );
    let alive: (i64,) = sqlx::query_as("select count(*) from secrets where id = any($1)")
        .bind(&[pending, pending2, pending3][..])
        .fetch_one(&server.pool)
        .await
        .expect("count the replaced seeds");
    assert_eq!(alive.0, 0, "every replaced pending seed is gone");
    // A second confirmation is a 409.
    let (status, _, text) = confirm_code(&server, &rotated, totp_code(&seed4)).await;
    assert_eq!(status, StatusCode::CONFLICT, "{text}");
}

/// Done when 2: every boundary status. An OIDC session may READ the status
/// but every mutation is 403; bearer-only 403; anonymous 401; malformed
/// bodies 400; five wrong codes cap the enrolment (the sixth is 429 with
/// `Retry-After`); and the disable needs the live password plus a FRESH
/// authenticator code: 204, cleared cookie, every session and token ended,
/// audited once — a recovery code cannot disable.
#[tokio::test]
async fn profile_totp_rejects_wrong_credentials() {
    let Some(server) = Server::start().await else {
        eprintln!("skipping: no test PostgreSQL reachable");
        return;
    };
    let mutations = [
        (ENROL, json!({"password": PASSWORD})),
        (CONFIRM, json!({"code": "123456"})),
        (DISABLE, json!({"password": PASSWORD, "code": "123456"})),
    ];
    // A hybrid account: an OIDC session reads the status, but every
    // mutation is 403 (the wrong session type).
    let hybrid = create_user(&server.state, "hyb-status", PASSWORD, false).await;
    let oidc = seed_oidc_session(&server, hybrid.id).await;
    let oidc_cookie = [(session::COOKIE_NAME, oidc.as_str())];
    let (status, _, text) = server.get_cookie(STATUS, &oidc).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_eq!(
        parse_json(&text),
        json!({"available": true, "enabled": false})
    );
    for (path, body) in &mutations {
        let (status, _, text) = server.post(path, &oidc_cookie, &[], body).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path} {text}");
    }
    // An OIDC-only account: the status is readable (available false), the
    // mutations are 403 (no local password to recheck).
    let oidc_only = create_oidc_only_user(&server, "oidc-only-h").await;
    let oidc2 = seed_oidc_session(&server, oidc_only).await;
    let oidc2_cookie = [(session::COOKIE_NAME, oidc2.as_str())];
    let (status, _, text) = server.get_cookie(STATUS, &oidc2).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_eq!(
        parse_json(&text),
        json!({"available": false, "enabled": false})
    );
    let (status, _, text) = server
        .post(ENROL, &oidc2_cookie, &[], &json!({"password": PASSWORD}))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{text}");
    // Bearer-only: a live API token is not a browser session — 403 on all
    // three mutations; anonymous is 401.
    let bearer = create_user(&server.state, "bearer-h", PASSWORD, false).await;
    let bearer_token = server.sign_in("bearer-h").await;
    let api = api_token(&server, bearer.id, &bearer_token, "bearer").await;
    let bearer_headers = [(header::AUTHORIZATION, format!("Bearer {api}"))];
    for (path, body) in &mutations {
        let (status, _, text) = server.post(path, &[], &bearer_headers, body).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path} {text}");
    }
    let (status, _, text) = server
        .post(ENROL, &[], &[], &json!({"password": PASSWORD}))
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{text}");
    // Malformed bodies are 400 before anything else.
    create_user(&server.state, "shape-h", PASSWORD, false).await;
    let shape = server.sign_in("shape-h").await;
    for (path, body) in [
        (ENROL, "not json"),
        (ENROL, ""),
        (ENROL, "{}"),
        (ENROL, "{\"password\":123}"),
        (ENROL, "{\"password\":\"x\",\"extra\":1}"),
        (CONFIRM, "{\"code\":\"12345\"}"),
        (CONFIRM, "{\"code\":\"abcdef\"}"),
        (CONFIRM, "{\"code\":\"123456\",\"x\":1}"),
        (CONFIRM, "nope"),
        (DISABLE, "{\"password\":\"x\"}"),
        (DISABLE, "{\"password\":\"x\",\"code\":\"12345\"}"),
        (DISABLE, "{\"password\":\"x\",\"code\":\"abcdef\"}"),
    ] {
        let (status, _, text) = server.post_raw(path, &shape, body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path} {body} -> {text}");
    }
    // Five wrong codes cap the pending enrolment: the sixth attempt is a
    // 429 with Retry-After even with the RIGHT code.
    let capped_user = create_user(&server.state, "cap-h", PASSWORD, false).await;
    let capped = server.sign_in("cap-h").await;
    let (_, _, seed) = enrol_api(&server, &capped, PASSWORD).await;
    let wrong = wrong_code(&totp_code(&seed));
    for _ in 0..5 {
        let (status, _, text) = server
            .post_cookie(CONFIRM, &capped, &json!({"code": wrong}))
            .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{text}");
    }
    let failures: (i16,) =
        sqlx::query_as("select failures from totp_enrolments where user_id = $1")
            .bind(capped_user.id)
            .fetch_one(&server.pool)
            .await
            .expect("read the failures");
    assert_eq!(failures.0, 5, "five failed submissions are counted");
    let (status, headers, text) = confirm_code(&server, &capped, totp_code(&seed)).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{text}");
    assert!(
        headers.contains_key(header::RETRY_AFTER),
        "the answer carries Retry-After"
    );
    // The disable matrix on an enrolled account.
    let off = create_user(&server.state, "off-h", PASSWORD, false).await;
    let off_token = server.sign_in("off-h").await;
    let _early = api_token(&server, off.id, &off_token, "early").await;
    let seed = [3u8; 20];
    enrol_store(&server, off.id, &seed).await;
    let fresh = totp_code(&seed);
    let body = json!({"password": "wrong password", "code": fresh});
    let (status, _, text) = server.post_cookie(DISABLE, &off_token, &body).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{text}");
    let (secret, _) = factor_link(&server, off.id).await;
    assert!(secret.is_some(), "the factor survived a wrong password");
    let body = json!({"password": PASSWORD, "code": wrong_code(&fresh)});
    let (status, _, text) = server.post_cookie(DISABLE, &off_token, &body).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{text}");
    let recovery = totp::new_recovery_codes().remove(0);
    let body = json!({"password": PASSWORD, "code": recovery});
    let (status, _, text) = server.post_cookie(DISABLE, &off_token, &body).await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "a recovery code cannot disable: {text}"
    );
    let body = json!({"password": PASSWORD, "code": fresh});
    let (status, headers, text) = server.post_cookie(DISABLE, &off_token, &body).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{text}");
    let attrs = cookie_attrs(&headers, session::COOKIE_NAME).expect("the cleared cookie");
    assert!(attrs.contains("Max-Age=0"), "{attrs}");
    // The factor state is gone, every session and token ended, audited once.
    let (secret, step) = factor_link(&server, off.id).await;
    assert!(
        secret.is_none() && step.is_none(),
        "all factor state is gone"
    );
    for sql in [
        "select count(*) from totp_recovery_codes where user_id = $1",
        "select count(*) from totp_enrolments where user_id = $1",
        "select count(*) from totp_login_challenges where user_id = $1",
        "select count(*) from sessions where user_id = $1",
    ] {
        let count: i64 = sqlx::query_scalar(sql)
            .bind(off.id)
            .fetch_one(&server.pool)
            .await
            .expect("count");
        assert_eq!(count, 0, "{sql}");
    }
    assert_eq!(unrevoked_tokens(&server, off.id).await, 0, "tokens revoked");
    let audits = disable_audits(&server, off.id).await;
    assert_eq!(audits.len(), 1, "exactly one audit row");
    assert_eq!(audits[0].actor_name, "off-h");
    assert_eq!(audits[0].outcome, "ok");
    assert_eq!(audits[0].target_kind, "user");
    assert!(audits[0].detail_absent, "no credential material in the row");
    let (status, _, _) = server.get_cookie("/api/auth/me", &off_token).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "the cookie is cleared");
}

/// Done when 3: activation serializes with credential issuance. A password
/// login, a personal-token mint and the confirmation all queue on the same
/// per-user lock; whichever order they take, the outcome is the same —
/// exactly ONE session survives (the rotated, verified one), no token is
/// unrevoked, the old cookie is dead and the verified session can mint.
#[tokio::test]
async fn activation_serializes_with_credential_issuance() {
    let Some(server) = Server::start().await else {
        eprintln!("skipping: no test PostgreSQL reachable");
        return;
    };
    let user = create_user(&server.state, "race-u", PASSWORD, false).await;
    let token = server.sign_in("race-u").await;
    let (_, _, seed) = enrol_api(&server, &token, PASSWORD).await;
    let _early = api_token(&server, user.id, &token, "early").await;
    // The gate holds the per-user row lock; the three credential operations
    // and the waiter all queue behind it.
    let mut gate = server.pool.begin().await.expect("the gate");
    sqlx::query("select id from users where id = $1 for update")
        .bind(user.id)
        .execute(&mut *gate)
        .await
        .expect("hold the user lock");
    let code = totp_code(&seed);
    let login_body = json!({"username": "race-u", "password": PASSWORD}).to_string();
    let mut late_bytes = [0u8; 32];
    rand::fill(&mut late_bytes[..]);
    let late_value = format!("nph_{}", URL_SAFE_NO_PAD.encode(late_bytes));
    // Pre-hashed values keep the racer lines short.
    let sh = session::token_hash(&token);
    let lh = session::token_hash(&late_value);
    let pool = server.pool.clone();
    let (confirm, login, _mint, ()) = tokio::join!(
        async {
            server
                .post_cookie(CONFIRM, &token, &json!({"code": code}))
                .await
        },
        async {
            server
                .call(Method::POST, LOGIN_PATH, &[], &[], Some(&login_body))
                .await
        },
        async { users::create_api_token(&server.pool, user.id, &sh, "late", &lh, 30).await },
        async move {
            wait_for_locks(&pool, 3).await;
            gate.commit().await.expect("release the racers");
        },
    );
    // The confirmation committed: 200 with the rotated session, `no-store`.
    assert_eq!(confirm.0, StatusCode::OK, "{}", confirm.2);
    assert!(no_store(&confirm.1), "the recovery-code answer is no-store");
    let rotated = cookie(&confirm.1, session::COOKIE_NAME).expect("the rotated cookie");
    assert_ne!(rotated, token, "the session rotated");
    // The login answered 200 (it ran first) or 202 (the factor is now on).
    assert!(
        login.0 == StatusCode::OK || login.0 == StatusCode::ACCEPTED,
        "login answered {}",
        login.0
    );
    // Exactly ONE session survives: the rotated, verified, password one.
    let rows: Vec<(Vec<u8>, String, bool)> = sqlx::query_as(
        "select token_hash, method::text, totp_verified_at is not null as verified from sessions where user_id = $1",
    )
    .bind(user.id)
    .fetch_all(&server.pool)
    .await
    .expect("read the sessions");
    assert_eq!(rows.len(), 1, "exactly one session survives the race");
    let (hash, method, verified) = &rows[0];
    assert_eq!(hash, &session::token_hash(&rotated));
    assert_eq!(method, "password");
    assert!(*verified, "the surviving session is verified");
    // No token is unrevoked, whatever order the mint took.
    assert_eq!(unrevoked_tokens(&server, user.id).await, 0);
    // The old cookie is dead; the verified session can mint.
    let (status, _, _) = server.get_cookie("/api/auth/me", &token).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let mint = json!({"name": "post-race", "expires_in_days": 30});
    let (status, _, text) = server
        .post_cookie("/api/profile/tokens", &rotated, &mint)
        .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "the verified session mints: {text}"
    );
}
