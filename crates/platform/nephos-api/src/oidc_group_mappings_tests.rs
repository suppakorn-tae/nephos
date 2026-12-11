//! Shared test helpers for `GET|PUT /api/auth/providers/{id}/group-mappings`.
//!
//! Every test runs over a fresh, migrated test database and returns early when
//! no test PostgreSQL is reachable (the harness prints why).

use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, Method, Request, StatusCode, header};
use nephos_store::identity_providers;
use nephos_store::users::{self, NewUser};
use nephos_store::{Database, TestDatabase};
use serde_json::{Value, json};
use tower::ServiceExt as _;
use uuid::Uuid;

use crate::AppState;
use crate::auth::hash;
use crate::oidc_group_mappings::GROUP_MAPPINGS_PATH;

pub(crate) const PASSWORD: &str = "correct horse battery";
pub(crate) const COOKIE: &str = "__Host-nephos";

/// A running API router over a fresh, migrated database.
pub(crate) struct TestServer {
    app: axum::Router,
    pub(crate) state: AppState,
    _database: TestDatabase,
}

impl TestServer {
    pub async fn start() -> Option<Self> {
        let database = match TestDatabase::new().await {
            Ok(database) => database,
            Err(e) => {
                eprintln!("oidc_group_mappings_tests: no test Postgres: {e}");
                return None;
            }
        };
        let db = match Database::connect(database.url()).await {
            Ok(db) => db,
            Err(e) => {
                eprintln!("oidc_group_mappings_tests: cannot connect: {e}");
                return None;
            }
        };
        let state = AppState::new(db);
        let app = crate::router(state.clone());
        Some(Self {
            app,
            state,
            _database: database,
        })
    }

    pub(crate) fn pool(&self) -> &sqlx::PgPool {
        self.state.db().pool()
    }

    pub(crate) async fn send(&self, request: Request<Body>) -> TestResponse {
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

pub(crate) struct TestResponse {
    pub(crate) status: StatusCode,
    pub(crate) headers: HeaderMap,
    pub(crate) text: String,
}

impl TestResponse {
    pub(crate) fn json(&self) -> Value {
        serde_json::from_str(&self.text).expect("a JSON body")
    }
}

fn request(
    method: Method,
    path: &str,
    body: Option<&Value>,
    cookie: Option<&str>,
    bearer: Option<&str>,
    content_type: Option<&str>,
) -> Request<Body> {
    let mut builder = Request::builder().method(method).uri(path);
    if let Some(token) = cookie {
        builder = builder.header(header::COOKIE, format!("{COOKIE}={token}"));
    }
    if let Some(token) = bearer {
        builder = builder.header(
            header::AUTHORIZATION,
            format!("Bearer {token}")
                .parse::<HeaderValue>()
                .expect("header value"),
        );
    }
    let body = match body {
        Some(value) => {
            builder = builder.header(
                header::CONTENT_TYPE,
                content_type.unwrap_or("application/json"),
            );
            Body::from(serde_json::to_vec(value).expect("a JSON body"))
        }
        None => Body::empty(),
    };
    builder.body(body).expect("a request")
}

pub(crate) async fn get_json(server: &TestServer, path: &str, token: Option<&str>) -> TestResponse {
    server
        .send(request(Method::GET, path, None, token, None, None))
        .await
}

pub(crate) async fn put_json(
    server: &TestServer,
    path: &str,
    body: Value,
    token: Option<&str>,
) -> TestResponse {
    server
        .send(request(Method::PUT, path, Some(&body), token, None, None))
        .await
}

pub(crate) async fn put_json_bearer(
    server: &TestServer,
    path: &str,
    body: Value,
    token: &str,
) -> TestResponse {
    server
        .send(request(
            Method::PUT,
            path,
            Some(&body),
            None,
            Some(token),
            None,
        ))
        .await
}

pub(crate) async fn put_raw(
    server: &TestServer,
    path: &str,
    bytes: Vec<u8>,
    content_type: &str,
    token: Option<&str>,
) -> TestResponse {
    let mut builder = Request::builder().method(Method::PUT).uri(path);
    if let Some(token) = token {
        builder = builder.header(header::COOKIE, format!("{COOKIE}={token}"));
    }
    builder = builder.header(header::CONTENT_TYPE, content_type);
    let request = builder.body(Body::from(bytes)).expect("a request");
    server.send(request).await
}

pub(crate) async fn create_user(
    state: &AppState,
    username: &str,
    password: &str,
    is_admin: bool,
) -> nephos_store::users::User {
    let hash_value = hash(password).expect("hash a password");
    users::create(
        state.db().pool(),
        None,
        &NewUser {
            username: username.to_owned(),
            first_name: "Test".to_owned(),
            last_name: "Person".to_owned(),
            email: Some(format!("{username}@example.com")),
            is_admin,
            password_hash: Some(hash_value),
            must_change: false,
        },
    )
    .await
    .expect("create user")
}

pub(crate) async fn sign_in(server: &TestServer, username: &str, password: &str) -> String {
    let response = server
        .send(request(
            Method::POST,
            "/api/auth/login",
            Some(&json!({ "username": username, "password": password })),
            None,
            None,
            None,
        ))
        .await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text);
    response
        .headers
        .get(header::SET_COOKIE)
        .and_then(|v| v.to_str().ok())
        .and_then(|cookie| cookie.split(';').next())
        .and_then(|pair| pair.split_once('='))
        .map(|(_, value)| value.to_owned())
        .expect("a session cookie")
}

pub(crate) async fn create_api_token(server: &TestServer, cookie: &str) -> String {
    let response = server
        .send(request(
            Method::POST,
            "/api/profile/tokens",
            Some(&json!({ "name": "scripts", "expires_in_days": 7 })),
            Some(cookie),
            None,
            None,
        ))
        .await;
    assert_eq!(response.status, StatusCode::CREATED, "{}", response.text);
    response.json()["token"].as_str().expect("token").to_owned()
}

/// Seeds a dummy client secret and returns its row id (mirrors the store's own
/// test helper).
pub(crate) async fn seed_secret(pool: &sqlx::PgPool) -> Uuid {
    let json = r#"{"version": 1, "active_key_id": "k1", "keys": {"k1": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="}}"#;
    let store =
        nephos_store::secrets::SecretStore::from_json(json.as_bytes()).expect("test key file");
    store
        .put(pool, "oidc", b"client-secret")
        .await
        .expect("put secret")
        .as_uuid()
}

/// Creates a provider and returns its id.
pub(crate) async fn create_provider(
    pool: &sqlx::PgPool,
    name: &str,
    enabled: bool,
    groups_claim: Option<&str>,
) -> Uuid {
    let provider = identity_providers::create_provider(
        pool,
        &identity_providers::NewProvider {
            name: name.to_owned(),
            issuer_url: format!("https://{name}.example.com"),
            client_id: "nephos".to_owned(),
            client_secret_id: nephos_store::secrets::SecretId::from_uuid(seed_secret(pool).await),
            scopes: "openid profile email".to_owned(),
            groups_claim: groups_claim.map(|s| s.to_owned()),
            auto_create_users: false,
            enabled,
        },
    )
    .await
    .expect("create provider");
    provider.id
}

/// Creates a project and returns its id.
pub(crate) async fn create_project(pool: &sqlx::PgPool, name: &str, created_by: Uuid) -> Uuid {
    nephos_store::projects::create_project(pool, name, None, created_by, None)
        .await
        .expect("create project")
        .id
}

/// The view of a mapping set returned by the API.
pub(crate) fn mappings_of(value: &Value) -> Vec<Value> {
    value["mappings"]
        .as_array()
        .expect("mappings array")
        .clone()
}

/// Creates a personal API token (using the given cookie) and then expires it
/// in the database, returning its plaintext value.
pub(crate) async fn expired_token(server: &TestServer, cookie: &str) -> String {
    let token = create_api_token(server, cookie).await;
    let id: Uuid = server
        .send(request(
            Method::GET,
            "/api/profile/tokens",
            None,
            Some(cookie),
            None,
            None,
        ))
        .await
        .json()[0]["id"]
        .as_str()
        .expect("token id")
        .parse()
        .expect("UUID");
    sqlx::query("update api_tokens set expires_at = now() - interval '1 day' where id = $1")
        .bind(id)
        .execute(server.pool())
        .await
        .expect("expire token");
    token
}

/// Builds a provider-scoped path by replacing the `{id}` placeholder.
pub(crate) fn provider_path(provider_id: Uuid) -> String {
    GROUP_MAPPINGS_PATH.replace("{id}", &provider_id.to_string())
}

/// Stores a mapping through the store layer.
pub(crate) fn store_mapping(
    group_name: &str,
    project_id: Uuid,
    role: &str,
) -> nephos_store::oidc_group_mappings::Mapping {
    nephos_store::oidc_group_mappings::Mapping {
        group_name: group_name.to_owned(),
        project_id,
        role: role.to_owned(),
    }
}

/// Builds a store `Actor` for a user id.
pub(crate) fn actor(user_id: Uuid) -> nephos_store::oidc_group_mappings::Actor<'static> {
    nephos_store::oidc_group_mappings::Actor {
        user_id,
        username: "admin",
        source_ip: None,
    }
}

/// Counts audit rows for a provider's replace action.
pub(crate) async fn audit_count(pool: &sqlx::PgPool, provider_id: Uuid) -> i64 {
    sqlx::query_scalar(
        "select count(*) from audit_log where action = 'oidc.group_mappings.replace' and target_id = $1",
    )
    .bind(provider_id)
    .fetch_one(pool)
    .await
    .expect("counts audit rows")
}
