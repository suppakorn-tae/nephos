//! HTTP tests for the two-phase password sign-in (#594): the pending
//! challenge cannot authorise anything, the throttling survives a rotated
//! challenge, and every documented error plus every credential change
//! answers exactly as the issue specifies. Runs against a real test
//! PostgreSQL; prints the reason and returns when none is reachable.

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use nephos_store::users::{self, totp as store_totp};
use nephos_store::{Database, TestDatabase, secrets::SecretStore};
use serde_json::{Value, json};
use tower::ServiceExt as _;
use uuid::Uuid;

use crate::AppState;
use crate::auth::test_support::{create_user, set_disabled};
use crate::auth::tests::PASSWORD;
use crate::auth::{LOGIN_PATH, session, totp};

use super::{LOGIN_TOTP_PATH, PENDING_COOKIE_NAME};

/// The test key file: one 32-byte key, enough to encrypt seeds in tests.
const TEST_KEYS: &[u8] = br#"{"version":1,"active_key_id":"test","keys":{"test":"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="}}"#;

/// One HTTP answer: the status, the headers, the raw body text and the
/// parsed JSON body (`Null` when the body is not JSON).
struct Answer {
    status: StatusCode,
    headers: HeaderMap,
    text: String,
    body: Value,
}

impl Answer {
    /// The `Set-Cookie` value for `name`, if the answer set one.
    fn cookie(&self, name: &str) -> Option<String> {
        self.headers
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .find_map(|pair| {
                let (key, rest) = pair.split_once('=')?;
                (key == name).then(|| rest.split(';').next().unwrap_or_default().to_owned())
            })
    }

    /// The full `Set-Cookie` attribute string for `name`.
    fn cookie_attrs(&self, name: &str) -> Option<String> {
        self.headers
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .find(|pair| pair.starts_with(&format!("{name}=")))
            .map(str::to_owned)
    }

    /// The parsed `Retry-After` header.
    fn retry_after(&self) -> Option<u64> {
        self.headers
            .get(header::RETRY_AFTER)?
            .to_str()
            .ok()?
            .parse()
            .ok()
    }
}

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
    /// a raw body (so tests can send malformed JSON on purpose).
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
        let text = String::from_utf8_lossy(&bytes).into_owned();
        Answer {
            status,
            headers,
            text: text.clone(),
            body: serde_json::from_str(&text).unwrap_or(Value::Null),
        }
    }

    /// `POST /api/auth/login` with the known password.
    async fn login(&self, username: &str) -> Answer {
        self.call(
            Method::POST,
            LOGIN_PATH,
            &[],
            &[],
            Some(&json!({ "username": username, "password": PASSWORD }).to_string()),
        )
        .await
    }

    /// `POST /api/auth/login/totp` with one factor.
    async fn complete(&self, pending: &str, body: Value) -> Answer {
        self.call(
            Method::POST,
            LOGIN_TOTP_PATH,
            &[(PENDING_COOKIE_NAME, pending)],
            &[],
            Some(&body.to_string()),
        )
        .await
    }
}

/// A 20-byte seed for the enrolled user under test.
fn fixed_seed(tag: u8) -> [u8; 20] {
    [tag; 20]
}

/// The current valid TOTP code for a seed.
fn totp_code(seed: &[u8; 20]) -> String {
    totp_rs::Builder::new()
        .with_secret(totp_rs::Secret::from(*seed))
        .build_noncompliant()
        .generate_current()
        .to_string()
}

/// A six-digit code guaranteed different from `valid`.
fn wrong_code(valid: &str) -> String {
    let last: u8 = valid.as_bytes()[5] - b'0';
    let replacement = if last == 1 { b'2' } else { b'1' };
    format!("{}{}", &valid[..5], replacement as char)
}

/// Enrols `user` with `seed`: the encrypted secret row plus the user link.
async fn enrol(server: &Server, user_id: Uuid, seed: &[u8; 20]) {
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

/// The first `10` codes of one fresh batch, in display form.
fn recovery_codes() -> Vec<String> {
    totp::new_recovery_codes()
}

/// Phase one on an enrolled user: `202`, the pending cookie, no session.
async fn challenge(server: &Server, username: &str) -> String {
    let answer = server.login(username).await;
    assert_eq!(answer.status, StatusCode::ACCEPTED, "{}", answer.text);
    assert_eq!(answer.body["totp_required"], json!(true));
    assert_eq!(answer.body["expires_in"], json!(300));
    assert_eq!(
        answer
            .headers
            .get(header::CACHE_CONTROL)
            .map(|v| v.to_str().unwrap_or("")),
        Some("no-store"),
        "the challenge must not be cached"
    );
    assert!(
        answer.cookie(session::COOKIE_NAME).is_none(),
        "a challenge must not start a session"
    );
    let pending = answer
        .cookie(PENDING_COOKIE_NAME)
        .expect("the pending cookie");
    // EP-08: the pending cookie is host-only, secure, HTTP-only, strict
    // and expires with the challenge (300 s).
    let attrs = answer
        .cookie_attrs(PENDING_COOKIE_NAME)
        .expect("pending attrs");
    for attribute in [
        "Path=/",
        "Secure",
        "HttpOnly",
        "SameSite=Strict",
        "Max-Age=300",
    ] {
        assert!(attrs.contains(attribute), "missing {attribute} in {attrs}");
    }
    pending
}

/// A fresh server plus one enrolled user; skips when no database exists.
async fn enrolled_server(tag: u8, username: &str) -> Option<(Server, Uuid, [u8; 20])> {
    let server = Server::start().await?;
    let user = create_user(&server.state, username, PASSWORD, false).await;
    let seed = fixed_seed(tag);
    enrol(&server, user.id, &seed).await;
    Some((server, user.id, seed))
}

/// A pending challenge cannot authorise anything by itself: it is not a
/// session, and it only ever completes one sign-in.
#[tokio::test]
async fn pending_login_cannot_authorize() {
    let Some((server, user_id, seed)) = enrolled_server(1, "pending-user").await else {
        eprintln!("skipping: no test PostgreSQL reachable");
        return;
    };
    let pending = challenge(&server, "pending-user").await;

    // The pending cookie is not a session: every protected route still
    // answers 401, and the completion endpoint with a wrong code does not
    // change that.
    let me = server
        .call(
            Method::GET,
            "/api/auth/me",
            &[(PENDING_COOKIE_NAME, &pending)],
            &[],
            None,
        )
        .await;
    assert_eq!(me.status, StatusCode::UNAUTHORIZED, "{}", me.text);
    assert!(me.cookie(session::COOKIE_NAME).is_none());

    let valid = totp_code(&seed);
    let wrong = server
        .complete(&pending, json!({ "code": wrong_code(&valid) }))
        .await;
    assert_eq!(wrong.status, StatusCode::UNAUTHORIZED, "{}", wrong.text);
    // A wrong factor leaves the challenge in place: nothing is cleared.
    assert!(wrong.cookie_attrs(PENDING_COOKIE_NAME).is_none());
    let me = server
        .call(
            Method::GET,
            "/api/auth/me",
            &[(PENDING_COOKIE_NAME, &pending)],
            &[],
            None,
        )
        .await;
    assert_eq!(me.status, StatusCode::UNAUTHORIZED);

    // The valid code completes the sign-in: the session cookie arrives,
    // the pending cookie is cleared, and the session row is recorded with
    // the TOTP proof (AUTH-05, AUTH-06).
    let done = server.complete(&pending, json!({ "code": valid })).await;
    assert_eq!(done.status, StatusCode::OK, "{}", done.text);
    assert_eq!(
        done.headers
            .get(header::CACHE_CONTROL)
            .map(|v| v.to_str().unwrap_or("")),
        Some("no-store")
    );
    let session_token = done
        .cookie(session::COOKIE_NAME)
        .expect("the session cookie");
    let cleared = done
        .cookie_attrs(PENDING_COOKIE_NAME)
        .expect("pending cleared");
    assert!(cleared.contains("Max-Age=0"), "{cleared}");
    let verified: bool =
        sqlx::query_scalar("select totp_verified_at is not null from sessions where user_id = $1")
            .bind(user_id)
            .fetch_one(&server.pool)
            .await
            .expect("the session row");
    assert!(verified, "OTP sign-in records the proof");
    let me = server
        .call(
            Method::GET,
            "/api/auth/me",
            &[(session::COOKIE_NAME, &session_token)],
            &[],
            None,
        )
        .await;
    assert_eq!(me.status, StatusCode::OK);

    // The consumed challenge is gone: replaying it fails as stale and
    // clears the pending cookie.
    let replay = server
        .complete(&pending, json!({ "code": totp_code(&seed) }))
        .await;
    assert_eq!(replay.status, StatusCode::UNAUTHORIZED, "{}", replay.text);
    let cleared = replay
        .cookie_attrs(PENDING_COOKIE_NAME)
        .expect("the replayed challenge is stale");
    assert!(cleared.contains("Max-Age=0"), "{cleared}");

    // A recovery code completes the same way, leaves the proof NULL, and
    // burns itself (EP-08: exactly one of the two factors per sign-in).
    let codes = recovery_codes();
    add_recovery_code(&server, user_id, &codes[0]).await;
    let pending = challenge(&server, "pending-user").await;
    let done = server
        .complete(&pending, json!({ "recovery_code": codes[0] }))
        .await;
    assert_eq!(done.status, StatusCode::OK, "{}", done.text);
    let verified: bool = sqlx::query_scalar(
        "select totp_verified_at is not null from sessions where user_id = $1 \
         order by created_at desc limit 1",
    )
    .bind(user_id)
    .fetch_one(&server.pool)
    .await
    .expect("the session row");
    assert!(!verified, "recovery leaves the proof NULL");
    let pending = challenge(&server, "pending-user").await;
    let reused = server
        .complete(&pending, json!({ "recovery_code": codes[0] }))
        .await;
    assert_eq!(reused.status, StatusCode::UNAUTHORIZED, "{}", reused.text);
}

/// The shared limiter spans factor failures and password sign-ins alike:
/// a rotated challenge does not reset the throttle (AUTH-05).
#[tokio::test]
async fn throttling_survives_challenge_rotation() {
    let Some((server, _user_id, seed)) = enrolled_server(2, "throttled-user").await else {
        eprintln!("skipping: no test PostgreSQL reachable");
        return;
    };
    let pending = challenge(&server, "throttled-user").await;
    let valid = totp_code(&seed);
    let wrong = wrong_code(&valid);

    // Five wrong codes: each commits one failure and answers 401.
    for attempt in 1..=5 {
        let answer = server.complete(&pending, json!({ "code": wrong })).await;
        assert_eq!(
            answer.status,
            StatusCode::UNAUTHORIZED,
            "attempt {attempt}: {}",
            answer.text
        );
    }
    // The challenge cap (five committed failures) now throttles every
    // further attempt with the same pending cookie — even the valid code.
    for attempt in ["wrong", "valid"] {
        let code = if attempt == "wrong" {
            wrong.clone()
        } else {
            valid.clone()
        };
        let answer = server.complete(&pending, json!({ "code": code })).await;
        assert_eq!(
            answer.status,
            StatusCode::TOO_MANY_REQUESTS,
            "{attempt}: {}",
            answer.text
        );
        assert!(answer.retry_after().is_some(), "{attempt}: Retry-After");
    }
    // Rotating the challenge by signing in again does not escape the
    // shared limiter: the password phase answers 429 too.
    let rotate = server.login("throttled-user").await;
    assert_eq!(
        rotate.status,
        StatusCode::TOO_MANY_REQUESTS,
        "{}",
        rotate.text
    );
    assert!(rotate.retry_after().is_some());
    assert!(rotate.cookie(PENDING_COOKIE_NAME).is_none());
}

/// Every documented error answer, and every credential change that must
/// make an old challenge stale (401 with the pending cookie cleared).
#[tokio::test]
async fn login_totp_errors_and_credential_changes() {
    let Some((server, _user_id, seed)) = enrolled_server(3, "error-user").await else {
        eprintln!("skipping: no test PostgreSQL reachable");
        return;
    };
    let pending = challenge(&server, "error-user").await;
    let valid = totp_code(&seed);

    // Malformed, mixed or unknown input is a 400 — never a 401 and never
    // a session; the challenge survives every one of them.
    for body in [
        "not json".to_owned(),
        String::new(),
        json!({}).to_string(),
        json!({ "code": valid, "recovery_code": "00000000-0000-0000-0000-000000000000" })
            .to_string(),
        json!({ "code": "12345" }).to_string(),
        json!({ "code": "abcdef" }).to_string(),
        json!({ "code": valid, "extra": 1 }).to_string(),
        json!({ "recovery_code": "not-a-recovery-code" }).to_string(),
    ] {
        let answer = server
            .call(
                Method::POST,
                LOGIN_TOTP_PATH,
                &[(PENDING_COOKIE_NAME, &pending)],
                &[],
                Some(&body),
            )
            .await;
        assert_eq!(
            answer.status,
            StatusCode::BAD_REQUEST,
            "{body}: {}",
            answer.text
        );
        assert!(answer.body.get("error").is_some(), "{body}: an error body");
        assert!(answer.cookie(session::COOKIE_NAME).is_none());
    }
    // No pending cookie and no bearer: 401, nothing else.
    let anonymous = server
        .call(
            Method::POST,
            LOGIN_TOTP_PATH,
            &[],
            &[],
            Some(&json!({ "code": valid }).to_string()),
        )
        .await;
    assert_eq!(
        anonymous.status,
        StatusCode::UNAUTHORIZED,
        "{}",
        anonymous.text
    );
    // A bearer alone never completes a sign-in: 403.
    let plain = create_user(&server.state, "bearer-user", PASSWORD, false).await;
    let session_token = server.login("bearer-user").await.token_or_panic();
    let mut bytes = [0u8; 32];
    rand::fill(&mut bytes[..]);
    let api_token = format!("nph_{}", URL_SAFE_NO_PAD.encode(bytes));
    users::create_api_token(
        &server.pool,
        plain.id,
        &session::token_hash(&session_token),
        "test",
        &session::token_hash(&api_token),
        30,
    )
    .await
    .expect("create the api token")
    .expect("a fresh name");
    let bearer_only = server
        .call(
            Method::POST,
            LOGIN_TOTP_PATH,
            &[],
            &[(header::AUTHORIZATION, format!("Bearer {api_token}"))],
            Some(&json!({ "code": valid }).to_string()),
        )
        .await;
    assert_eq!(
        bearer_only.status,
        StatusCode::FORBIDDEN,
        "{}",
        bearer_only.text
    );

    // A credential change makes the old challenge stale: 401 plus the
    // pending cookie cleared. Each change gets its own enrolled user.
    for (tag, username, change) in [
        (4u8, "changed-user", Change::Password),
        (5, "reset-user", Change::AdminReset),
        (6, "disabled-user", Change::Disabled),
    ] {
        let user = create_user(&server.state, username, PASSWORD, false).await;
        let tag_seed = fixed_seed(tag);
        enrol(&server, user.id, &tag_seed).await;
        let pending = challenge(&server, username).await;
        change_credential(&server, username, change).await;
        let stale = server
            .complete(&pending, json!({ "code": totp_code(&tag_seed) }))
            .await;
        assert_eq!(
            stale.status,
            StatusCode::UNAUTHORIZED,
            "{username}: {}",
            stale.text
        );
        let cleared = stale
            .cookie_attrs(PENDING_COOKIE_NAME)
            .unwrap_or_else(|| panic!("{username}: the pending cookie is cleared"));
        assert!(cleared.contains("Max-Age=0"), "{username}: {cleared}");
        assert!(stale.cookie(session::COOKIE_NAME).is_none());
    }
}

/// The credential change a stale-challenge case applies.
enum Change {
    /// The user changes their own password through the store.
    Password,
    /// An admin resets the user's TOTP factor.
    AdminReset,
    /// The account is disabled.
    Disabled,
}

/// Applies `change` to `username` through the store.
async fn change_credential(server: &Server, username: &str, change: Change) {
    let user = users::find_by_username(&server.pool, username)
        .await
        .expect("find the user")
        .expect("the user exists");
    match change {
        Change::Password => {
            let hash = crate::auth::password::hash("a different password").expect("hash");
            users::set_password(&server.pool, user.id, &hash, false)
                .await
                .expect("change the password");
        }
        Change::AdminReset => {
            // The admin signs in normally (unenrolled), then resets the
            // target through the store with its live session.
            let admin = create_user(&server.state, "admin-user", PASSWORD, true).await;
            let token = server.login("admin-user").await.token_or_panic();
            let outcome = store_totp::reset_totp(
                &server.pool,
                admin.id,
                &session::token_hash(&token),
                user.id,
            )
            .await
            .expect("reset the factor");
            assert!(
                matches!(outcome, store_totp::ResetOutcome::Reset),
                "{outcome:?}"
            );
        }
        Change::Disabled => {
            set_disabled(&server.state, &user, true).await;
        }
    }
}

impl Answer {
    /// The session token, failing the test with the body when absent.
    fn token_or_panic(&self) -> String {
        self.cookie(session::COOKIE_NAME)
            .unwrap_or_else(|| panic!("a session cookie in {}", self.text))
    }
}
