//! Test helpers for the auth routes: a router over a throwaway database, a
//! request builder and the parts of a response the tests read.
//!
//! Every test that needs the database calls [`TestServer::start`] and returns
//! early when there is none (the harness prints why), the same pattern as the
//! other database tests in the workspace.

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use nephos_store::users::{self, NewUser, User, UserChange};
use nephos_store::{Database, TestDatabase};
use serde_json::Value;
use tower::ServiceExt as _;

use crate::AppState;
use crate::auth::password;

/// A running API router with its own fresh, migrated database.
pub struct TestServer {
    app: Router,
    /// The state the router was built with, for tests that also use the
    /// store directly.
    pub state: AppState,
    _database: TestDatabase,
}

impl TestServer {
    /// Starts a server, or `None` when no test PostgreSQL is reachable.
    pub async fn start() -> Option<Self> {
        let database = TestDatabase::new().await.ok()?;
        let db = Database::connect(database.url()).await.ok()?;
        let state = AppState::new(db);
        let app = crate::router(state.clone());
        Some(Self {
            app,
            state,
            _database: database,
        })
    }

    /// The database pool behind the router.
    pub fn pool(&self) -> &sqlx::PgPool {
        self.state.db().pool()
    }

    /// Sends one request through the real router.
    pub async fn send(&self, request: Request<Body>) -> TestResponse {
        let response = self
            .app
            .clone()
            .oneshot(request)
            .await
            .expect("the router answers");
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .expect("a response body");
        TestResponse {
            status,
            headers,
            text: String::from_utf8_lossy(&bytes).into_owned(),
        }
    }
}

/// A response, with the pieces the tests check.
pub struct TestResponse {
    /// Status code.
    pub status: StatusCode,
    /// Headers, including `Set-Cookie` and `Retry-After`.
    pub headers: HeaderMap,
    /// The body as text.
    pub text: String,
}

impl TestResponse {
    /// The `Set-Cookie` header, if the answer set one.
    pub fn set_cookie(&self) -> Option<String> {
        self.headers
            .get(header::SET_COOKIE)?
            .to_str()
            .ok()
            .map(str::to_owned)
    }

    /// The session token from `Set-Cookie`, if the answer set one.
    pub fn token(&self) -> Option<String> {
        let cookie = self.set_cookie()?;
        let pair = cookie.split(';').next()?;
        let (_, value) = pair.split_once('=')?;
        Some(value.to_owned())
    }

    /// The parsed `Retry-After` header, if the answer set one.
    pub fn retry_after(&self) -> Option<u64> {
        self.headers
            .get(header::RETRY_AFTER)?
            .to_str()
            .ok()?
            .parse()
            .ok()
    }

    /// The body as JSON.
    pub fn json(&self) -> Value {
        serde_json::from_str(&self.text).expect("a JSON body")
    }
}

/// Builds a request with an optional session cookie.
pub fn request(
    method: Method,
    path: &str,
    body: Option<&Value>,
    token: Option<&str>,
) -> Request<Body> {
    let mut builder = Request::builder().method(method).uri(path);
    if let Some(token) = token {
        builder = builder.header(header::COOKIE, format!("{COOKIE}={token}"));
    }
    let body = match body {
        Some(value) => {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
            Body::from(serde_json::to_vec(value).expect("a JSON body"))
        }
        None => Body::empty(),
    };
    builder.body(body).expect("a request")
}

/// The cookie name, so a test cannot build a request with the wrong one.
const COOKIE: &str = crate::auth::session::COOKIE_NAME;

/// `POST` with a JSON body.
pub async fn post_json(
    server: &TestServer,
    path: &str,
    body: Value,
    token: Option<&str>,
) -> TestResponse {
    server
        .send(request(Method::POST, path, Some(&body), token))
        .await
}

/// `PATCH` with a JSON body.
pub async fn patch_json(
    server: &TestServer,
    path: &str,
    body: Value,
    token: Option<&str>,
) -> TestResponse {
    server
        .send(request(Method::PATCH, path, Some(&body), token))
        .await
}

/// `GET` with an optional session cookie.
pub async fn get_json(server: &TestServer, path: &str, token: Option<&str>) -> TestResponse {
    server.send(request(Method::GET, path, None, token)).await
}

/// Creates a user with a known password, bypassing the API.
pub async fn create_user(state: &AppState, username: &str, password: &str, is_admin: bool) -> User {
    let hash = password::hash(password).expect("hash a password");
    users::create(
        state.db().pool(),
        None,
        &NewUser {
            username: username.to_owned(),
            first_name: "Test".to_owned(),
            last_name: "Person".to_owned(),
            email: Some(format!("{username}@example.com")),
            is_admin,
            password_hash: Some(hash),
            must_change: false,
        },
    )
    .await
    .expect("create a user")
}

/// Signs in and returns the session token.
pub async fn sign_in(server: &TestServer, username: &str, password: &str) -> String {
    let response = post_json(
        server,
        crate::auth::login::LOGIN_PATH,
        serde_json::json!({ "username": username, "password": password }),
        None,
    )
    .await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text);
    response.token().expect("a session cookie")
}

/// Disables or enables a user through the store.
pub async fn set_disabled(state: &AppState, user: &User, disabled: bool) {
    let change = UserChange {
        first_name: user.first_name.clone(),
        last_name: user.last_name.clone(),
        email: user.email.clone(),
        is_admin: user.is_admin,
        disabled,
    };
    users::update(state.db().pool(), user.id, &change)
        .await
        .expect("update a user");
}

/// Generates a unique username for tests to avoid collisions when running in parallel.
pub fn unique_username(base: &str) -> String {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let counter = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("time is after 1970")
        .subsec_nanos();
    format!("{base}-{pid}-{counter}-{nanos}")
}
