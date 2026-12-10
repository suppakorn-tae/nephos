//! Tests for the admin Cloudflare connection routes, against a fake
//! Cloudflare API (`CfClient::with_base_url`) and a real test database.
//!
//! The fake server scripts the two calls the routes make — token
//! verification and zone listing — so the tests can prove the routes verify
//! before storing, never leak the token, and answer the documented status
//! codes. Runs only where a test PostgreSQL is reachable (like the other
//! store-backed tests); otherwise it prints the reason and returns.

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use nephos_store::users::{self, NewUser};
use nephos_store::{Database, TestDatabase, secrets::SecretStore};
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

use crate::AppState;
use crate::auth::{LOGIN_PATH, hash};

use super::cloudflare::{
    CONNECTION_PATH, CONNECTIONS_PATH, PROJECT_ZONES_PATH, SYNC_PATH, ZONE_DEFAULT_PATH,
};
use super::cloudflare_fake::{Behaviour, FakeCloudflare, zone};

/// The password for the test users.
const PASSWORD: &str = "correct horse battery";
/// The cookie the session rides in.
const COOKIE: &str = "__Host-nephos";
/// The Cloudflare account id the fake server expects.
const ACCOUNT: &str = "acct-123";
/// The API token under test; must never appear in a response or the database.
const TOKEN: &str = "cf-test-token-363-secret";
/// Any well-formed id: the routes refuse before any lookup.
const SOME_ID: &str = "00000000-0000-7000-8000-000000000000";
/// The test key file: one 32-byte key, enough to encrypt tokens in tests.
const TEST_KEYS: &[u8] = br#"{"version":1,"active_key_id":"test","keys":{"test":"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="}}"#;

/// One HTTP answer: the status, the response headers, the raw body text and
/// the decoded JSON body (`Null` when the body is not JSON).
struct Answer {
    status: StatusCode,
    headers: axum::http::HeaderMap,
    text: String,
    body: Value,
}

/// The router under test over a fresh database and a fake Cloudflare API.
struct Server {
    app: Router,
    pool: sqlx::PgPool,
    _cf: tokio::task::JoinHandle<()>,
    _db: TestDatabase,
}

impl Server {
    /// Starts a router over a fresh database with a fake Cloudflare API.
    /// `None` (with a printed reason) when no test PostgreSQL is reachable.
    async fn start(fake: FakeCloudflare) -> Option<Self> {
        let (base, cf) = fake.start().await;
        let db = match TestDatabase::new().await {
            Ok(db) => db,
            Err(error) => {
                eprintln!("skipping: no test PostgreSQL reachable: {error}");
                return None;
            }
        };
        let database = match Database::connect(db.url()).await {
            Ok(database) => database,
            Err(error) => {
                eprintln!("skipping: could not connect to the test database: {error}");
                return None;
            }
        };
        let pool = database.pool().clone();
        let mut state = AppState::new(database);
        state.secrets = Some(SecretStore::from_json(TEST_KEYS).expect("the test key file"));
        state.cloudflare_api_base = Some(base);
        Some(Self {
            app: crate::router(state),
            pool,
            _cf: cf,
            _db: db,
        })
    }

    /// Runs a request through the router; the body may be JSON or `None`.
    async fn call(
        &self,
        method: axum::http::Method,
        path: &str,
        cookie: Option<&str>,
        body: Option<Value>,
    ) -> Answer {
        let mut builder = Request::builder().method(method).uri(path);
        if let Some(cookie) = cookie {
            builder = builder.header(header::COOKIE, format!("{COOKIE}={cookie}"));
        }
        let body = match body {
            Some(value) => {
                builder = builder.header(header::CONTENT_TYPE, "application/json");
                Body::from(serde_json::to_vec(&value).expect("encode the body"))
            }
            None => Body::empty(),
        };
        let response = self
            .app
            .clone()
            .oneshot(builder.body(body).expect("build the request"))
            .await
            .expect("call the router");
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .expect("read the body");
        Answer {
            status,
            body: serde_json::from_slice(&bytes).unwrap_or(Value::Null),
            text: String::from_utf8_lossy(&bytes).into_owned(),
            headers,
        }
    }
}

/// Creates a user directly in the database.
async fn create_user(pool: &sqlx::PgPool, username: &str, is_admin: bool) {
    let password_hash = hash(PASSWORD).expect("hash the password");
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
    .expect("create the user");
}

/// Signs a user in and returns the session cookie value.
async fn sign_in(server: &Server, username: &str) -> String {
    let answer = server
        .call(
            axum::http::Method::POST,
            LOGIN_PATH,
            None,
            Some(json!({"username": username, "password": PASSWORD})),
        )
        .await;
    assert_eq!(answer.status, StatusCode::OK, "the sign-in failed");
    let set_cookie = answer
        .headers
        .get(header::SET_COOKIE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .and_then(|pair| pair.strip_prefix("__Host-nephos="))
        .expect("the answer sets a session cookie");
    set_cookie.to_owned()
}

/// Creates the admin user and signs in; returns the session cookie.
async fn admin_cookie(server: &Server) -> String {
    create_user(&server.pool, "admin", true).await;
    sign_in(server, "admin").await
}

/// The request body for `POST /api/admin/connections/cloudflare`.
fn create_body(name: &str, account_id: &str, token: &str) -> Value {
    json!({"name": name, "account_id": account_id, "api_token": token})
}

/// The connection id from a create answer.
fn connection_id(answer: &Answer) -> Uuid {
    answer.body["id"]
        .as_str()
        .and_then(|id| Uuid::parse_str(id).ok())
        .expect("the answer carries a connection id")
}

/// The zone ids from a create answer, in answer order.
fn zone_ids(answer: &Answer) -> Vec<Uuid> {
    answer.body["zones"]
        .as_array()
        .expect("the answer carries zones")
        .iter()
        .map(|zone| {
            zone["id"]
                .as_str()
                .and_then(|id| Uuid::parse_str(id).ok())
                .expect("the zone carries an id")
        })
        .collect()
}

/// Fills the `{id}` placeholder of a route template.
fn route(path: &str, id: impl std::fmt::Display) -> String {
    path.replace("{id}", &id.to_string())
}

/// Asserts no connection and no secret is stored.
async fn assert_nothing_stored(server: &Server) {
    let connections: i64 = sqlx::query_scalar("select count(*) from cloudflare_connections")
        .fetch_one(&server.pool)
        .await
        .expect("count the connections");
    assert_eq!(connections, 0, "a refused create still stored a connection");
    let secrets: i64 = sqlx::query_scalar("select count(*) from secrets")
        .fetch_one(&server.pool)
        .await
        .expect("count the secrets");
    assert_eq!(secrets, 0, "a refused create still stored a secret");
}

#[tokio::test]
async fn non_admin_gets_403() {
    let Some(server) = Server::start(FakeCloudflare::new(ACCOUNT)).await else {
        return;
    };
    create_user(&server.pool, "tae", false).await;
    let cookie = sign_in(&server, "tae").await;
    let routes = [
        (axum::http::Method::GET, CONNECTIONS_PATH.to_owned(), None),
        (
            axum::http::Method::POST,
            CONNECTIONS_PATH.to_owned(),
            Some(create_body("primary", ACCOUNT, TOKEN)),
        ),
        (
            axum::http::Method::DELETE,
            route(CONNECTION_PATH, SOME_ID),
            None,
        ),
        (axum::http::Method::POST, route(SYNC_PATH, SOME_ID), None),
        (
            axum::http::Method::PUT,
            route(ZONE_DEFAULT_PATH, SOME_ID),
            None,
        ),
        (
            axum::http::Method::PUT,
            route(PROJECT_ZONES_PATH, SOME_ID),
            Some(json!({"zone_ids": []})),
        ),
    ];

    // Signed out: every route answers 401.
    for (method, path, body) in &routes {
        let answer = server.call(method.clone(), path, None, body.clone()).await;
        assert_eq!(answer.status, StatusCode::UNAUTHORIZED, "{method} {path}");
    }
    // Signed in as a non-administrator: every route answers 403.
    for (method, path, body) in &routes {
        let answer = server
            .call(method.clone(), path, Some(&cookie), body.clone())
            .await;
        assert_eq!(answer.status, StatusCode::FORBIDDEN, "{method} {path}");
    }
}

#[tokio::test]
async fn rejected_token_is_400_and_nothing_stored() {
    let fake = FakeCloudflare::new(ACCOUNT);
    let Some(server) = Server::start(fake.clone()).await else {
        return;
    };
    let cookie = admin_cookie(&server).await;

    // Cloudflare refuses the token: 400 with the message and the hint.
    fake.script(Behaviour {
        token_active: false,
        zones: Vec::new(),
    })
    .await;
    let answer = server
        .call(
            axum::http::Method::POST,
            CONNECTIONS_PATH,
            Some(&cookie),
            Some(create_body("primary", ACCOUNT, TOKEN)),
        )
        .await;
    assert_eq!(answer.status, StatusCode::BAD_REQUEST);
    let message = answer.body["error"].as_str().expect("an error message");
    assert!(
        message.contains("Cloudflare rejected the token"),
        "the 400 says what happened: {message}"
    );
    assert!(
        message.contains("use a token scoped to Cloudflare Tunnel and DNS edit"),
        "the 400 carries the hint: {message}"
    );
    assert_nothing_stored(&server).await;

    // The token works but sees no zones in the account: 400, nothing stored.
    fake.script(Behaviour {
        token_active: true,
        zones: Vec::new(),
    })
    .await;
    let answer = server
        .call(
            axum::http::Method::POST,
            CONNECTIONS_PATH,
            Some(&cookie),
            Some(create_body("primary", ACCOUNT, TOKEN)),
        )
        .await;
    assert_eq!(answer.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        answer.body["error"],
        "the token sees no zones in this account"
    );
    assert_nothing_stored(&server).await;
}

#[tokio::test]
async fn create_stores_and_lists_zones() {
    let fake = FakeCloudflare::new(ACCOUNT);
    fake.script(Behaviour {
        token_active: true,
        zones: vec![
            zone("cf-zone-a", "a.example.com"),
            zone("cf-zone-b", "b.example.com"),
        ],
    })
    .await;
    let Some(server) = Server::start(fake).await else {
        return;
    };
    let cookie = admin_cookie(&server).await;

    let created = server
        .call(
            axum::http::Method::POST,
            CONNECTIONS_PATH,
            Some(&cookie),
            Some(create_body("primary", ACCOUNT, TOKEN)),
        )
        .await;
    assert_eq!(created.status, StatusCode::CREATED);
    assert_eq!(created.body["name"], "primary");
    assert_eq!(created.body["account_id"], ACCOUNT);
    let id = connection_id(&created);
    let zones = created.body["zones"].as_array().expect("the zones");
    assert_eq!(zones.len(), 2);
    assert_eq!(zones[0]["name"], "a.example.com");
    assert_eq!(zones[0]["is_default"], false);
    assert!(Uuid::parse_str(zones[0]["id"].as_str().expect("a zone id")).is_ok());

    // The connection and its zones are stored; the token is encrypted.
    let stored: (String, String) =
        sqlx::query_as("select name, account_id from cloudflare_connections where id = $1")
            .bind(id)
            .fetch_one(&server.pool)
            .await
            .expect("the connection row");
    assert_eq!(stored, ("primary".to_owned(), ACCOUNT.to_owned()));
    let zone_rows: i64 =
        sqlx::query_scalar("select count(*) from cloudflare_zones where connection_id = $1")
            .bind(id)
            .fetch_one(&server.pool)
            .await
            .expect("count the zones");
    assert_eq!(zone_rows, 2);
    let secrets = SecretStore::from_json(TEST_KEYS).expect("the test key file");
    let token = nephos_store::cloudflare::connection_token(&server.pool, &secrets, id)
        .await
        .expect("read the token")
        .expect("a token");
    assert_eq!(token, TOKEN, "the stored token decrypts to the one sent");
    let ciphertext: Vec<u8> = sqlx::query_scalar("select ciphertext from secrets")
        .fetch_one(&server.pool)
        .await
        .expect("the ciphertext");
    assert_ne!(
        ciphertext,
        TOKEN.as_bytes(),
        "the token is encrypted at rest"
    );

    // The list route answers the same view.
    let listed = server
        .call(
            axum::http::Method::GET,
            CONNECTIONS_PATH,
            Some(&cookie),
            None,
        )
        .await;
    assert_eq!(listed.status, StatusCode::OK);
    let listed = listed.body.as_array().expect("a list").clone();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0], created.body, "the list matches the create");

    // The same name again: 409 with the store's message.
    let again = server
        .call(
            axum::http::Method::POST,
            CONNECTIONS_PATH,
            Some(&cookie),
            Some(create_body("primary", ACCOUNT, TOKEN)),
        )
        .await;
    assert_eq!(again.status, StatusCode::CONFLICT);
    assert_eq!(again.body["error"], "connection name is taken");
}

#[tokio::test]
async fn responses_never_contain_the_token() {
    let fake = FakeCloudflare::new(ACCOUNT);
    let Some(server) = Server::start(fake.clone()).await else {
        return;
    };
    let cookie = admin_cookie(&server).await;

    // The rejection path too: no Cloudflare detail, no token.
    fake.script(Behaviour {
        token_active: false,
        zones: Vec::new(),
    })
    .await;
    let refused = server
        .call(
            axum::http::Method::POST,
            CONNECTIONS_PATH,
            Some(&cookie),
            Some(create_body("primary", ACCOUNT, TOKEN)),
        )
        .await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST);
    assert!(!refused.text.contains(TOKEN), "the 400 leaks the token");

    fake.script(Behaviour {
        token_active: true,
        zones: vec![zone("cf-zone-a", "a.example.com")],
    })
    .await;
    let created = server
        .call(
            axum::http::Method::POST,
            CONNECTIONS_PATH,
            Some(&cookie),
            Some(create_body("primary", ACCOUNT, TOKEN)),
        )
        .await;
    assert_eq!(created.status, StatusCode::CREATED);
    assert!(!created.text.contains(TOKEN), "the 201 leaks the token");
    let id = connection_id(&created);

    let listed = server
        .call(
            axum::http::Method::GET,
            CONNECTIONS_PATH,
            Some(&cookie),
            None,
        )
        .await;
    assert!(!listed.text.contains(TOKEN), "the list leaks the token");

    let synced = server
        .call(
            axum::http::Method::POST,
            &route(SYNC_PATH, id),
            Some(&cookie),
            None,
        )
        .await;
    assert_eq!(synced.status, StatusCode::OK);
    assert!(!synced.text.contains(TOKEN), "the sync leaks the token");

    let deleted = server
        .call(
            axum::http::Method::DELETE,
            &route(CONNECTION_PATH, id),
            Some(&cookie),
            None,
        )
        .await;
    assert_eq!(deleted.status, StatusCode::NO_CONTENT);
    assert!(!deleted.text.contains(TOKEN), "the delete leaks the token");
}

#[tokio::test]
async fn delete_with_routes_is_409() {
    let fake = FakeCloudflare::new(ACCOUNT);
    fake.script(Behaviour {
        token_active: true,
        zones: vec![
            zone("cf-zone-a", "a.example.com"),
            zone("cf-zone-b", "b.example.com"),
        ],
    })
    .await;
    let Some(server) = Server::start(fake).await else {
        return;
    };
    let cookie = admin_cookie(&server).await;

    let created = server
        .call(
            axum::http::Method::POST,
            CONNECTIONS_PATH,
            Some(&cookie),
            Some(create_body("primary", ACCOUNT, TOKEN)),
        )
        .await;
    assert_eq!(created.status, StatusCode::CREATED);
    let id = connection_id(&created);
    let zone_id = zone_ids(&created)[0];

    // A published route on the connection's zone blocks the delete.
    let project_id: Uuid =
        sqlx::query_scalar("insert into projects (name) values ('test') returning id")
            .fetch_one(&server.pool)
            .await
            .expect("the project");
    sqlx::query(
        "with app as (insert into resources (project_id, kind, name) values ($1, 'vm', 'app') returning id),
              route as (insert into resources (project_id, kind, name) values ($1, 'route', 'app-web') returning id),
              endpoint as (insert into endpoints (resource_id, name, port) select id, 'http', 80 from app returning id)
         insert into public_routes (id, endpoint_id, zone_id, hostname)
         select route.id, endpoint.id, $2, 'app.a.example.com' from route, endpoint",
    )
    .bind(project_id)
    .bind(zone_id)
    .execute(&server.pool)
    .await
    .expect("the published route");

    let blocked = server
        .call(
            axum::http::Method::DELETE,
            &route(CONNECTION_PATH, id),
            Some(&cookie),
            None,
        )
        .await;
    assert_eq!(blocked.status, StatusCode::CONFLICT);
    assert_eq!(blocked.body["error"], "connection has published routes");
    let listed = server
        .call(
            axum::http::Method::GET,
            CONNECTIONS_PATH,
            Some(&cookie),
            None,
        )
        .await;
    assert_eq!(
        listed.body.as_array().expect("the list").len(),
        1,
        "the refused delete kept the connection"
    );

    // Without the route the delete goes through, token and all.
    sqlx::query("delete from public_routes")
        .execute(&server.pool)
        .await
        .expect("delete the route");
    let deleted = server
        .call(
            axum::http::Method::DELETE,
            &route(CONNECTION_PATH, id),
            Some(&cookie),
            None,
        )
        .await;
    assert_eq!(deleted.status, StatusCode::NO_CONTENT);
    let listed = server
        .call(
            axum::http::Method::GET,
            CONNECTIONS_PATH,
            Some(&cookie),
            None,
        )
        .await;
    assert_eq!(listed.body.as_array().expect("the list").len(), 0);
    let secrets: i64 = sqlx::query_scalar("select count(*) from secrets")
        .fetch_one(&server.pool)
        .await
        .expect("count the secrets");
    assert_eq!(secrets, 0, "the delete removed the encrypted token");
}

#[tokio::test]
async fn set_default_zone() {
    let fake = FakeCloudflare::new(ACCOUNT);
    fake.script(Behaviour {
        token_active: true,
        zones: vec![
            zone("cf-zone-a", "a.example.com"),
            zone("cf-zone-b", "b.example.com"),
        ],
    })
    .await;
    let Some(server) = Server::start(fake).await else {
        return;
    };
    let cookie = admin_cookie(&server).await;

    let created = server
        .call(
            axum::http::Method::POST,
            CONNECTIONS_PATH,
            Some(&cookie),
            Some(create_body("primary", ACCOUNT, TOKEN)),
        )
        .await;
    assert_eq!(created.status, StatusCode::CREATED);
    let ids = zone_ids(&created);

    let answer = server
        .call(
            axum::http::Method::PUT,
            &route(ZONE_DEFAULT_PATH, ids[0]),
            Some(&cookie),
            None,
        )
        .await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT);
    let listed = server
        .call(
            axum::http::Method::GET,
            CONNECTIONS_PATH,
            Some(&cookie),
            None,
        )
        .await;
    let zones = listed.body[0]["zones"].as_array().expect("the zones");
    assert_eq!(zones[0]["name"], "a.example.com");
    assert_eq!(zones[0]["is_default"], true);
    assert_eq!(zones[1]["is_default"], false);

    // Setting the other zone moves the flag.
    let answer = server
        .call(
            axum::http::Method::PUT,
            &route(ZONE_DEFAULT_PATH, ids[1]),
            Some(&cookie),
            None,
        )
        .await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT);
    let listed = server
        .call(
            axum::http::Method::GET,
            CONNECTIONS_PATH,
            Some(&cookie),
            None,
        )
        .await;
    let zones = listed.body[0]["zones"].as_array().expect("the zones");
    assert_eq!(zones[0]["is_default"], false);
    assert_eq!(zones[1]["is_default"], true);

    // An unknown zone is refused.
    let answer = server
        .call(
            axum::http::Method::PUT,
            &route(ZONE_DEFAULT_PATH, SOME_ID),
            Some(&cookie),
            None,
        )
        .await;
    assert_eq!(answer.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn project_zone_limit() {
    let fake = FakeCloudflare::new(ACCOUNT);
    fake.script(Behaviour {
        token_active: true,
        zones: vec![
            zone("cf-zone-a", "a.example.com"),
            zone("cf-zone-b", "b.example.com"),
        ],
    })
    .await;
    let Some(server) = Server::start(fake).await else {
        return;
    };
    let cookie = admin_cookie(&server).await;

    let created = server
        .call(
            axum::http::Method::POST,
            CONNECTIONS_PATH,
            Some(&cookie),
            Some(create_body("primary", ACCOUNT, TOKEN)),
        )
        .await;
    assert_eq!(created.status, StatusCode::CREATED);
    let ids = zone_ids(&created);
    let answer = server
        .call(
            axum::http::Method::PUT,
            &route(ZONE_DEFAULT_PATH, ids[0]),
            Some(&cookie),
            None,
        )
        .await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT);

    let project_id: Uuid =
        sqlx::query_scalar("insert into projects (name) values ('web') returning id")
            .fetch_one(&server.pool)
            .await
            .expect("the project");

    // Limit the project to zone b.
    let answer = server
        .call(
            axum::http::Method::PUT,
            &route(PROJECT_ZONES_PATH, project_id),
            Some(&cookie),
            Some(json!({"zone_ids": [ids[1]]})),
        )
        .await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT);
    let limited = nephos_store::cloudflare::project_zones(&server.pool, project_id)
        .await
        .expect("the project zones");
    assert_eq!(limited.len(), 1);
    assert_eq!(limited[0].name, "b.example.com");

    // An empty list falls back to the default zone.
    let answer = server
        .call(
            axum::http::Method::PUT,
            &route(PROJECT_ZONES_PATH, project_id),
            Some(&cookie),
            Some(json!({"zone_ids": []})),
        )
        .await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT);
    let limited = nephos_store::cloudflare::project_zones(&server.pool, project_id)
        .await
        .expect("the project zones");
    assert_eq!(limited.len(), 1);
    assert_eq!(limited[0].name, "a.example.com");

    // Unknown projects and unknown zones are refused with 404.
    let answer = server
        .call(
            axum::http::Method::PUT,
            &route(PROJECT_ZONES_PATH, SOME_ID),
            Some(&cookie),
            Some(json!({"zone_ids": []})),
        )
        .await;
    assert_eq!(answer.status, StatusCode::NOT_FOUND);
    let answer = server
        .call(
            axum::http::Method::PUT,
            &route(PROJECT_ZONES_PATH, project_id),
            Some(&cookie),
            Some(json!({"zone_ids": [SOME_ID]})),
        )
        .await;
    assert_eq!(answer.status, StatusCode::NOT_FOUND);
}
