//! Tests for the admin Tailscale connection routes, against a fake
//! Tailscale API (`TsClient::with_base_url`) and a real test database.
//!
//! The fake server scripts the two calls the routes make — the OAuth token
//! exchange and the device listing — so the tests can prove the routes
//! verify before storing, never leak the secret, and answer the documented
//! status codes. Runs only where a test PostgreSQL is reachable (like the
//! other store-backed tests); otherwise it prints the reason and returns.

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

use super::tailscale::{CONNECTION_PATH, CONNECTIONS_PATH};
use super::tailscale_fake::{Behaviour, FakeTailscale};

/// The password for the test users.
const PASSWORD: &str = "correct horse battery";
/// The cookie the session rides in.
const COOKIE: &str = "__Host-nephos";
/// The tailnet the fake server serves.
const TAILNET: &str = "example.com";
/// The OAuth client id the routes send to Tailscale.
const CLIENT_ID: &str = "fake-client-id";
/// The OAuth client secret under test; must never appear in a response or
/// the database in plaintext.
const SECRET: &str = "ts-oauth-secret-368-never-leak";
/// Any well-formed id: the routes refuse before any lookup.
const SOME_ID: &str = "00000000-0000-7000-8000-000000000000";
/// The test key file: one 32-byte key, enough to encrypt secrets in tests.
const TEST_KEYS: &[u8] = br#"{"version":1,"active_key_id":"test","keys":{"test":"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="}}"#;

/// One HTTP answer: the status, the response headers, the raw body text and
/// the decoded JSON body (`Null` when the body is not JSON).
struct Answer {
    status: StatusCode,
    headers: axum::http::HeaderMap,
    text: String,
    body: Value,
}

/// The router under test over a fresh database and a fake Tailscale API.
struct Server {
    app: Router,
    pool: sqlx::PgPool,
    _ts: tokio::task::JoinHandle<()>,
    _db: TestDatabase,
}

impl Server {
    /// Starts a router over a fresh database with a fake Tailscale API.
    /// `None` (with a printed reason) when no test PostgreSQL is reachable.
    async fn start(fake: FakeTailscale) -> Option<Self> {
        let (base, ts) = fake.start().await;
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
        state.tailscale_api_base = Some(base);
        Some(Self {
            app: crate::router(state),
            pool,
            _ts: ts,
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

/// The request body for `POST /api/admin/connections/tailscale`.
fn create_body(name: &str, device_tag: Option<&str>, project_id: Option<Uuid>) -> Value {
    let mut body = json!({
        "name": name,
        "tailnet": TAILNET,
        "oauth_client_id": CLIENT_ID,
        "oauth_client_secret": SECRET,
    });
    if let Some(tag) = device_tag {
        body["device_tag"] = json!(tag);
    }
    if let Some(project) = project_id {
        body["project_id"] = json!(project);
    }
    body
}

/// The connection id from a create answer.
fn connection_id(answer: &Answer) -> Uuid {
    answer.body["id"]
        .as_str()
        .and_then(|id| Uuid::parse_str(id).ok())
        .expect("the answer carries a connection id")
}

/// Fills the `{id}` placeholder of a route template.
fn route(path: &str, id: impl std::fmt::Display) -> String {
    path.replace("{id}", &id.to_string())
}

/// Asserts no connection and no secret is stored.
async fn assert_nothing_stored(server: &Server) {
    let connections: i64 = sqlx::query_scalar("select count(*) from tailscale_connections")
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
    let Some(server) = Server::start(FakeTailscale::new()).await else {
        return;
    };
    create_user(&server.pool, "tae", false).await;
    let cookie = sign_in(&server, "tae").await;
    let routes = [
        (axum::http::Method::GET, CONNECTIONS_PATH.to_owned(), None),
        (
            axum::http::Method::POST,
            CONNECTIONS_PATH.to_owned(),
            Some(create_body("primary", None, None)),
        ),
        (
            axum::http::Method::DELETE,
            route(CONNECTION_PATH, SOME_ID),
            None,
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
async fn rejected_client_is_400_and_nothing_stored() {
    let fake = FakeTailscale::new();
    let Some(server) = Server::start(fake.clone()).await else {
        return;
    };
    let cookie = admin_cookie(&server).await;

    // Tailscale refuses the OAuth client: 400 with the message and the hint.
    fake.script(Behaviour {
        oauth_accepted: false,
    })
    .await;
    let answer = server
        .call(
            axum::http::Method::POST,
            CONNECTIONS_PATH,
            Some(&cookie),
            Some(create_body("primary", None, None)),
        )
        .await;
    assert_eq!(answer.status, StatusCode::BAD_REQUEST);
    let message = answer.body["error"].as_str().expect("an error message");
    assert!(
        message.contains("Tailscale rejected the OAuth client"),
        "the 400 says what happened: {message}"
    );
    assert!(
        message.contains("the client needs the devices and auth_keys scopes"),
        "the 400 carries the hint: {message}"
    );
    assert_nothing_stored(&server).await;
}

#[tokio::test]
async fn create_and_list() {
    let fake = FakeTailscale::new();
    let Some(server) = Server::start(fake).await else {
        return;
    };
    let cookie = admin_cookie(&server).await;

    // The global connection, without a device tag: the store defaults it.
    let created = server
        .call(
            axum::http::Method::POST,
            CONNECTIONS_PATH,
            Some(&cookie),
            Some(create_body("primary", None, None)),
        )
        .await;
    assert_eq!(created.status, StatusCode::CREATED);
    assert_eq!(created.body["name"], "primary");
    assert_eq!(created.body["tailnet"], TAILNET);
    assert_eq!(created.body["oauth_client_id"], CLIENT_ID);
    assert_eq!(created.body["device_tag"], "tag:nephos");
    assert_eq!(created.body["project_id"], Value::Null);
    assert!(
        created.body["created_at"]
            .as_str()
            .is_some_and(|stamp| !stamp.is_empty())
    );
    let id = connection_id(&created);
    assert!(Uuid::parse_str(id.as_hyphenated().to_string().as_str()).is_ok());

    // The connection is stored and the secret is encrypted at rest.
    let stored: (String, String, String, String) = sqlx::query_as(
        "select name, tailnet, oauth_client_id, device_tag from tailscale_connections where id = $1",
    )
    .bind(id)
    .fetch_one(&server.pool)
    .await
    .expect("the connection row");
    assert_eq!(
        stored,
        (
            "primary".to_owned(),
            TAILNET.to_owned(),
            CLIENT_ID.to_owned(),
            "tag:nephos".to_owned()
        )
    );
    let secrets = SecretStore::from_json(TEST_KEYS).expect("the test key file");
    let plaintext = nephos_store::tailscale::connection_secret(&server.pool, &secrets, id)
        .await
        .expect("read the secret")
        .expect("a secret");
    assert_eq!(
        plaintext, SECRET,
        "the stored secret decrypts to the one sent"
    );
    let ciphertext: Vec<u8> = sqlx::query_scalar("select ciphertext from secrets")
        .fetch_one(&server.pool)
        .await
        .expect("the ciphertext");
    assert_ne!(
        ciphertext,
        SECRET.as_bytes(),
        "the secret is encrypted at rest"
    );

    // A project-scoped connection keeps its own tag and project.
    let project_id: Uuid =
        sqlx::query_scalar("insert into projects (name) values ('test') returning id")
            .fetch_one(&server.pool)
            .await
            .expect("the project");
    let scoped = server
        .call(
            axum::http::Method::POST,
            CONNECTIONS_PATH,
            Some(&cookie),
            Some(create_body("scoped", Some("tag:runner"), Some(project_id))),
        )
        .await;
    assert_eq!(scoped.status, StatusCode::CREATED);
    assert_eq!(scoped.body["name"], "scoped");
    assert_eq!(scoped.body["device_tag"], "tag:runner");
    assert_eq!(scoped.body["project_id"], json!(project_id));

    // The list route answers both, in name order, with the same views.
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
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[0], created.body, "the list matches the create");
    assert_eq!(listed[1], scoped.body, "the list matches the scoped create");

    // Another global connection is refused: the store's partial unique index
    // arbitrates the global slot before the name key, so the message is the
    // global one whatever the name.
    let again = server
        .call(
            axum::http::Method::POST,
            CONNECTIONS_PATH,
            Some(&cookie),
            Some(create_body("primary", None, None)),
        )
        .await;
    assert_eq!(again.status, StatusCode::CONFLICT);
    assert_eq!(
        again.body["error"],
        "a global Tailscale connection already exists"
    );
}

#[tokio::test]
async fn responses_never_contain_the_secret() {
    let fake = FakeTailscale::new();
    let Some(server) = Server::start(fake.clone()).await else {
        return;
    };
    let cookie = admin_cookie(&server).await;

    // The rejection path too: no Tailscale detail, no secret.
    fake.script(Behaviour {
        oauth_accepted: false,
    })
    .await;
    let refused = server
        .call(
            axum::http::Method::POST,
            CONNECTIONS_PATH,
            Some(&cookie),
            Some(create_body("primary", None, None)),
        )
        .await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST);
    assert!(!refused.text.contains(SECRET), "the 400 leaks the secret");

    fake.script(Behaviour {
        oauth_accepted: true,
    })
    .await;
    let created = server
        .call(
            axum::http::Method::POST,
            CONNECTIONS_PATH,
            Some(&cookie),
            Some(create_body("primary", None, None)),
        )
        .await;
    assert_eq!(created.status, StatusCode::CREATED);
    assert!(!created.text.contains(SECRET), "the 201 leaks the secret");
    let id = connection_id(&created);

    let listed = server
        .call(
            axum::http::Method::GET,
            CONNECTIONS_PATH,
            Some(&cookie),
            None,
        )
        .await;
    assert_eq!(listed.status, StatusCode::OK);
    assert!(!listed.text.contains(SECRET), "the list leaks the secret");

    let deleted = server
        .call(
            axum::http::Method::DELETE,
            &route(CONNECTION_PATH, id),
            Some(&cookie),
            None,
        )
        .await;
    assert_eq!(deleted.status, StatusCode::NO_CONTENT);
    assert!(
        !deleted.text.contains(SECRET),
        "the delete leaks the secret"
    );
}

#[tokio::test]
async fn second_global_is_409() {
    let fake = FakeTailscale::new();
    let Some(server) = Server::start(fake).await else {
        return;
    };
    let cookie = admin_cookie(&server).await;

    let first = server
        .call(
            axum::http::Method::POST,
            CONNECTIONS_PATH,
            Some(&cookie),
            Some(create_body("global-a", None, None)),
        )
        .await;
    assert_eq!(first.status, StatusCode::CREATED);

    // A second global connection is refused, whatever the name.
    let second = server
        .call(
            axum::http::Method::POST,
            CONNECTIONS_PATH,
            Some(&cookie),
            Some(create_body("global-b", None, None)),
        )
        .await;
    assert_eq!(second.status, StatusCode::CONFLICT);
    assert_eq!(
        second.body["error"],
        "a global Tailscale connection already exists"
    );
    let secrets: i64 = sqlx::query_scalar("select count(*) from secrets")
        .fetch_one(&server.pool)
        .await
        .expect("count the secrets");
    assert_eq!(secrets, 1, "the refused create cleaned up its secret");

    // A project-scoped connection is still allowed next to the global one.
    let project_id: Uuid =
        sqlx::query_scalar("insert into projects (name) values ('test') returning id")
            .fetch_one(&server.pool)
            .await
            .expect("the project");
    let scoped = server
        .call(
            axum::http::Method::POST,
            CONNECTIONS_PATH,
            Some(&cookie),
            Some(create_body("scoped", None, Some(project_id))),
        )
        .await;
    assert_eq!(scoped.status, StatusCode::CREATED);
}

#[tokio::test]
async fn delete_with_nodes_is_409() {
    let fake = FakeTailscale::new();
    let Some(server) = Server::start(fake).await else {
        return;
    };
    let cookie = admin_cookie(&server).await;

    let created = server
        .call(
            axum::http::Method::POST,
            CONNECTIONS_PATH,
            Some(&cookie),
            Some(create_body("primary", None, None)),
        )
        .await;
    assert_eq!(created.status, StatusCode::CREATED);
    let id = connection_id(&created);

    // A Tailscale node on the connection blocks the delete.
    sqlx::query(
        "with project as (insert into projects (name) values ('test') returning id),
             resource as (
                 insert into resources (project_id, kind, name)
                 select id, 'vpc', 'test-vpc' from project returning id
             ), vpc as (
                 insert into vpcs (id, vrf_vni, sdn_zone)
                 select id, 6000, 'testvpc' from resource returning id), node as (
                 insert into resources (project_id, kind, name)
                 select id, 'tsnode', 'test-node' from project returning id)
             insert into tailscale_nodes (id, connection_id, node_type, vpc_id)
             select node.id, $1, 'network', vpc.id from node, vpc",
    )
    .bind(id)
    .execute(&server.pool)
    .await
    .expect("the Tailscale node");

    let blocked = server
        .call(
            axum::http::Method::DELETE,
            &route(CONNECTION_PATH, id),
            Some(&cookie),
            None,
        )
        .await;
    assert_eq!(blocked.status, StatusCode::CONFLICT);
    assert_eq!(blocked.body["error"], "connection has Tailscale nodes");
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
    let secrets: i64 = sqlx::query_scalar("select count(*) from secrets")
        .fetch_one(&server.pool)
        .await
        .expect("count the secrets");
    assert_eq!(secrets, 1, "the refused delete kept the secret");

    // Without the node the delete goes through, secret and all.
    sqlx::query("delete from tailscale_nodes")
        .execute(&server.pool)
        .await
        .expect("delete the node");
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
    assert_eq!(secrets, 0, "the delete removed the encrypted secret");
}
