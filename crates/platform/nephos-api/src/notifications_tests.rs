//! Tests for the notification feed (MON-05, ACC-04): the feed is scoped to
//! the caller's projects, resolved alerts leave it, the unread count follows
//! the caller's own read state, and marking an alert read is idempotent and
//! never touches an alert outside the caller's projects.
//!
//! Every test runs over a fresh, migrated test database and returns early
//! when no test PostgreSQL is reachable (the harness prints why).

use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use nephos_store::{Database, TestDatabase, alerts, projects, users};
use serde_json::Value;
use tower::ServiceExt as _;
use uuid::Uuid;

use crate::AppState;
use crate::auth::hash;
use crate::notifications::{NOTIFICATION_READ_PATH, NOTIFICATIONS_PATH, NOTIFICATIONS_UNREAD_PATH};

const PASSWORD: &str = "correct horse battery";
const COOKIE: &str = "__Host-nephos";

/// A running API router over a fresh, migrated database.
struct TestServer {
    app: axum::Router,
    state: AppState,
    _database: TestDatabase,
}

impl TestServer {
    async fn start() -> Option<Self> {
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

    fn pool(&self) -> &sqlx::PgPool {
        self.state.db().pool()
    }

    async fn send(&self, request: Request<Body>) -> TestResponse {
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

struct TestResponse {
    status: StatusCode,
    headers: HeaderMap,
    text: String,
}

impl TestResponse {
    fn json(&self) -> Value {
        serde_json::from_str(&self.text).expect("a JSON body")
    }
}

async fn get(server: &TestServer, path: &str, cookie: Option<&str>) -> TestResponse {
    let mut builder = Request::builder().method(Method::GET).uri(path);
    if let Some(token) = cookie {
        builder = builder.header(header::COOKIE, format!("{COOKIE}={token}"));
    }
    server
        .send(builder.body(Body::empty()).expect("a request"))
        .await
}

async fn post_empty(server: &TestServer, path: &str, cookie: Option<&str>) -> TestResponse {
    let mut builder = Request::builder().method(Method::POST).uri(path);
    if let Some(token) = cookie {
        builder = builder.header(header::COOKIE, format!("{COOKIE}={token}"));
    }
    server
        .send(builder.body(Body::empty()).expect("a request"))
        .await
}

/// The mark-read path of one alert.
fn read_path(alert_id: Uuid) -> String {
    NOTIFICATION_READ_PATH.replace("{alert_id}", &alert_id.to_string())
}

async fn create_user(state: &AppState, username: &str) -> Uuid {
    let hash_value = hash(PASSWORD).expect("hash a password");
    users::create(
        state.db().pool(),
        None,
        &users::NewUser {
            username: username.to_owned(),
            first_name: "Test".to_owned(),
            last_name: "Person".to_owned(),
            email: Some(format!("{username}@example.com")),
            is_admin: false,
            password_hash: Some(hash_value),
            must_change: false,
        },
    )
    .await
    .expect("create user")
    .id
}

async fn sign_in(server: &TestServer, username: &str) -> String {
    let response = server
        .send(
            Request::builder()
                .method(Method::POST)
                .uri("/api/auth/login")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&serde_json::json!({
                        "username": username,
                        "password": PASSWORD,
                    }))
                    .expect("a JSON body"),
                ))
                .expect("a request"),
        )
        .await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text);
    response
        .headers
        .get(header::SET_COOKIE)
        .and_then(|value| value.to_str().ok())
        .and_then(|cookie| cookie.split(';').next())
        .and_then(|pair| pair.split_once('='))
        .map(|(_, value)| value.to_owned())
        .expect("a session cookie")
}

async fn create_project(pool: &sqlx::PgPool, owner: Uuid, name: &str) -> Uuid {
    projects::create_project(pool, name, Some("test project"), owner, None)
        .await
        .expect("create project")
        .id
}

async fn add_member(pool: &sqlx::PgPool, project_id: Uuid, user_id: Uuid, added_by: Uuid) {
    projects::add_member(pool, project_id, user_id, "member", added_by)
        .await
        .expect("add member");
}

async fn create_resource(pool: &sqlx::PgPool, project_id: Uuid, name: &str) -> Uuid {
    sqlx::query_scalar::<_, Uuid>(
        "insert into resources (project_id, kind, name) values ($1, $2, $3) returning id",
    )
    .bind(project_id)
    .bind("vm")
    .bind(name)
    .fetch_one(pool)
    .await
    .expect("create resource")
}

async fn raise_alert(
    pool: &sqlx::PgPool,
    project_id: Uuid,
    resource: Uuid,
    alert_type: &str,
    message: &str,
) -> Uuid {
    alerts::create(pool, project_id, resource, alert_type, message)
        .await
        .expect("raise alert")
        .id
}

/// How many `alert_reads` rows one user has for one alert.
async fn read_rows(pool: &sqlx::PgPool, alert_id: Uuid, user_id: Uuid) -> i64 {
    sqlx::query_scalar::<_, i64>(
        "select count(*) from alert_reads where alert_id = $1 and user_id = $2",
    )
    .bind(alert_id)
    .bind(user_id)
    .fetch_one(pool)
    .await
    .expect("count read rows")
}

#[tokio::test]
async fn anonymous_callers_are_rejected() {
    let Some(server) = TestServer::start().await else {
        eprintln!("notifications_tests: no test Postgres");
        return;
    };
    let anonymous_alert = read_path(Uuid::now_v7());
    for (method, path) in [
        (Method::GET, NOTIFICATIONS_PATH),
        (Method::GET, NOTIFICATIONS_UNREAD_PATH),
        (Method::POST, anonymous_alert.as_str()),
    ] {
        let response = server
            .send(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .body(Body::empty())
                    .expect("a request"),
            )
            .await;
        assert_eq!(
            response.status,
            StatusCode::UNAUTHORIZED,
            "{path} answered {}",
            response.status
        );
    }
}

#[tokio::test]
async fn feed_is_scoped_to_the_callers_projects() {
    let Some(server) = TestServer::start().await else {
        eprintln!("notifications_tests: no test Postgres");
        return;
    };
    let server = &server;
    let pool = server.pool();
    let alice = create_user(&server.state, "alice").await;
    let bob = create_user(&server.state, "bob").await;
    let carol = create_user(&server.state, "carol").await;
    let alpha = create_project(pool, alice, "alpha").await;
    let beta = create_project(pool, carol, "beta").await;
    add_member(pool, alpha, bob, alice).await;
    let alpha_vm = create_resource(pool, alpha, "alpha-1").await;
    let beta_volume = create_resource(pool, beta, "data-1").await;
    let alpha_alert = raise_alert(
        pool,
        alpha,
        alpha_vm,
        "vm_stopped",
        "alpha-1 stopped unexpectedly",
    )
    .await;
    let beta_alert = raise_alert(
        pool,
        beta,
        beta_volume,
        "fs_full",
        "data-1 filesystem over 90%",
    )
    .await;

    // Alice owns alpha and sees only alpha's alert.
    let alice_cookie = sign_in(server, "alice").await;
    let feed = get(server, NOTIFICATIONS_PATH, Some(&alice_cookie)).await;
    assert_eq!(feed.status, StatusCode::OK, "{}", feed.text);
    let alerts = feed.json();
    assert_eq!(alerts.as_array().expect("an array").len(), 1);
    assert_eq!(alerts[0]["id"], alpha_alert.to_string());
    assert_eq!(alerts[0]["project_id"], alpha.to_string());
    assert_eq!(alerts[0]["alert_type"], "vm_stopped");
    assert_eq!(alerts[0]["message"], "alpha-1 stopped unexpectedly");
    assert!(alerts[0]["read_at"].is_null(), "a fresh alert is unread");

    // Bob is a member of alpha and sees the same one alert.
    let bob_cookie = sign_in(server, "bob").await;
    let feed = get(server, NOTIFICATIONS_PATH, Some(&bob_cookie)).await;
    assert_eq!(feed.status, StatusCode::OK, "{}", feed.text);
    let alerts = feed.json();
    assert_eq!(alerts.as_array().expect("an array").len(), 1);
    assert_eq!(alerts[0]["id"], alpha_alert.to_string());

    // Carol owns beta and sees only beta's alert.
    let carol_cookie = sign_in(server, "carol").await;
    let feed = get(server, NOTIFICATIONS_PATH, Some(&carol_cookie)).await;
    assert_eq!(feed.status, StatusCode::OK, "{}", feed.text);
    let alerts = feed.json();
    assert_eq!(alerts.as_array().expect("an array").len(), 1);
    assert_eq!(alerts[0]["id"], beta_alert.to_string());
}

#[tokio::test]
async fn user_without_projects_sees_an_empty_feed() {
    let Some(server) = TestServer::start().await else {
        eprintln!("notifications_tests: no test Postgres");
        return;
    };
    create_user(&server.state, "dave").await;
    let cookie = sign_in(&server, "dave").await;

    let feed = get(&server, NOTIFICATIONS_PATH, Some(&cookie)).await;
    assert_eq!(feed.status, StatusCode::OK, "{}", feed.text);
    assert_eq!(feed.json(), serde_json::json!([]));

    let unread = get(&server, NOTIFICATIONS_UNREAD_PATH, Some(&cookie)).await;
    assert_eq!(unread.status, StatusCode::OK, "{}", unread.text);
    assert_eq!(unread.json()["unread"], 0);
}

#[tokio::test]
async fn resolved_alerts_leave_the_feed() {
    let Some(server) = TestServer::start().await else {
        eprintln!("notifications_tests: no test Postgres");
        return;
    };
    let server = &server;
    let pool = server.pool();
    let alice = create_user(&server.state, "alice").await;
    let alpha = create_project(pool, alice, "alpha").await;
    let vm = create_resource(pool, alpha, "alpha-1").await;
    let alert = raise_alert(pool, alpha, vm, "cpu_high", "alpha-1 CPU above 95%").await;
    let cookie = sign_in(server, "alice").await;

    assert!(alerts::resolve(pool, alert).await.expect("resolve"));

    let feed = get(server, NOTIFICATIONS_PATH, Some(&cookie)).await;
    assert_eq!(feed.status, StatusCode::OK, "{}", feed.text);
    assert_eq!(
        feed.json(),
        serde_json::json!([]),
        "resolved leaves the feed"
    );

    let unread = get(server, NOTIFICATIONS_UNREAD_PATH, Some(&cookie)).await;
    assert_eq!(unread.status, StatusCode::OK, "{}", unread.text);
    assert_eq!(unread.json()["unread"], 0);
}

#[tokio::test]
async fn feed_is_newest_first() {
    let Some(server) = TestServer::start().await else {
        eprintln!("notifications_tests: no test Postgres");
        return;
    };
    let server = &server;
    let pool = server.pool();
    let alice = create_user(&server.state, "alice").await;
    let alpha = create_project(pool, alice, "alpha").await;
    let older_vm = create_resource(pool, alpha, "alpha-1").await;
    let newer_vm = create_resource(pool, alpha, "alpha-2").await;
    let older = raise_alert(pool, alpha, older_vm, "vm_stopped", "alpha-1 stopped").await;
    let newer = raise_alert(pool, alpha, newer_vm, "vm_stopped", "alpha-2 stopped").await;
    // Backdate the first alert so the order cannot depend on wall clocks.
    sqlx::query("update alerts set raised_at = raised_at - interval '1 hour' where id = $1")
        .bind(older)
        .execute(pool)
        .await
        .expect("backdate");
    let cookie = sign_in(server, "alice").await;

    let feed = get(server, NOTIFICATIONS_PATH, Some(&cookie)).await;
    assert_eq!(feed.status, StatusCode::OK, "{}", feed.text);
    let alerts = feed.json();
    assert_eq!(alerts[0]["id"], newer.to_string(), "newest first");
    assert_eq!(alerts[1]["id"], older.to_string());
}

#[tokio::test]
async fn unread_count_follows_the_callers_own_read_state() {
    let Some(server) = TestServer::start().await else {
        eprintln!("notifications_tests: no test Postgres");
        return;
    };
    let server = &server;
    let pool = server.pool();
    let alice = create_user(&server.state, "alice").await;
    let bob = create_user(&server.state, "bob").await;
    let alpha = create_project(pool, alice, "alpha").await;
    add_member(pool, alpha, bob, alice).await;
    let vm1 = create_resource(pool, alpha, "alpha-1").await;
    let vm2 = create_resource(pool, alpha, "alpha-2").await;
    let vm3 = create_resource(pool, alpha, "alpha-3").await;
    let first = raise_alert(pool, alpha, vm1, "vm_stopped", "alpha-1 stopped").await;
    let second = raise_alert(pool, alpha, vm2, "fs_full", "alpha-2 filesystem over 90%").await;
    let third = raise_alert(pool, alpha, vm3, "cpu_high", "alpha-3 CPU above 95%").await;
    let alice_cookie = sign_in(server, "alice").await;
    let bob_cookie = sign_in(server, "bob").await;

    let unread = get(server, NOTIFICATIONS_UNREAD_PATH, Some(&alice_cookie)).await;
    assert_eq!(unread.json()["unread"], 3, "all three are unread");

    // Alice reads one; the resolved one leaves the count too.
    let marked = post_empty(server, &read_path(first), Some(&alice_cookie)).await;
    assert_eq!(marked.status, StatusCode::NO_CONTENT, "{}", marked.text);
    alerts::resolve(pool, third).await.expect("resolve third");

    let unread = get(server, NOTIFICATIONS_UNREAD_PATH, Some(&alice_cookie)).await;
    assert_eq!(
        unread.json()["unread"],
        1,
        "read and resolved leave the count"
    );

    // Alice's feed still lists the read alert but not the resolved one.
    let feed = get(server, NOTIFICATIONS_PATH, Some(&alice_cookie)).await;
    let alerts = feed.json();
    let ids: Vec<String> = alerts
        .as_array()
        .expect("an array")
        .iter()
        .map(|alert| alert["id"].as_str().expect("an id").to_owned())
        .collect();
    assert!(
        ids.contains(&first.to_string()),
        "the read alert stays listed"
    );
    assert!(ids.contains(&second.to_string()));
    assert!(
        !ids.contains(&third.to_string()),
        "the resolved alert left the feed"
    );

    // Bob never read anything: his count is untouched (per-user read state).
    let unread = get(server, NOTIFICATIONS_UNREAD_PATH, Some(&bob_cookie)).await;
    assert_eq!(unread.json()["unread"], 2, "bob still has two unread");
}

#[tokio::test]
async fn mark_read_is_idempotent_and_per_user() {
    let Some(server) = TestServer::start().await else {
        eprintln!("notifications_tests: no test Postgres");
        return;
    };
    let server = &server;
    let pool = server.pool();
    let alice = create_user(&server.state, "alice").await;
    let bob = create_user(&server.state, "bob").await;
    let alpha = create_project(pool, alice, "alpha").await;
    add_member(pool, alpha, bob, alice).await;
    let vm = create_resource(pool, alpha, "alpha-1").await;
    let alert = raise_alert(pool, alpha, vm, "vm_stopped", "alpha-1 stopped").await;
    let alice_cookie = sign_in(server, "alice").await;
    let bob_cookie = sign_in(server, "bob").await;

    let first = post_empty(server, &read_path(alert), Some(&alice_cookie)).await;
    assert_eq!(first.status, StatusCode::NO_CONTENT, "{}", first.text);
    let second = post_empty(server, &read_path(alert), Some(&alice_cookie)).await;
    assert_eq!(
        second.status,
        StatusCode::NO_CONTENT,
        "marking twice is a no-op: {}",
        second.text
    );
    assert_eq!(read_rows(pool, alert, alice).await, 1, "one read row");

    // Alice's feed now shows the alert as read.
    let feed = get(server, NOTIFICATIONS_PATH, Some(&alice_cookie)).await;
    let alerts = feed.json();
    assert_eq!(alerts[0]["id"], alert.to_string());
    assert!(
        !alerts[0]["read_at"].is_null(),
        "alice's read_at is set: {}",
        feed.text
    );

    // Bob's feed still shows it unread: one user's mark never changes
    // another's list.
    let feed = get(server, NOTIFICATIONS_PATH, Some(&bob_cookie)).await;
    let alerts = feed.json();
    assert_eq!(alerts[0]["id"], alert.to_string());
    assert!(alerts[0]["read_at"].is_null(), "bob's read_at stays null");
}

#[tokio::test]
async fn mark_read_refuses_alerts_outside_the_callers_projects() {
    let Some(server) = TestServer::start().await else {
        eprintln!("notifications_tests: no test Postgres");
        return;
    };
    let server = &server;
    let pool = server.pool();
    let alice = create_user(&server.state, "alice").await;
    let bob = create_user(&server.state, "bob").await;
    let carol = create_user(&server.state, "carol").await;
    let alpha = create_project(pool, alice, "alpha").await;
    let beta = create_project(pool, carol, "beta").await;
    add_member(pool, alpha, bob, alice).await;
    let alpha_vm = create_resource(pool, alpha, "alpha-1").await;
    let beta_volume = create_resource(pool, beta, "data-1").await;
    let alpha_alert = raise_alert(pool, alpha, alpha_vm, "vm_stopped", "alpha-1 stopped").await;
    let beta_alert = raise_alert(pool, beta, beta_volume, "fs_full", "data-1 over 90%").await;
    let bob_cookie = sign_in(server, "bob").await;
    let carol_cookie = sign_in(server, "carol").await;

    // Bob (member of alpha) cannot mark beta's alert read.
    let refused = post_empty(server, &read_path(beta_alert), Some(&bob_cookie)).await;
    assert_eq!(refused.status, StatusCode::NOT_FOUND, "{}", refused.text);
    assert_eq!(
        read_rows(pool, beta_alert, bob).await,
        0,
        "no read row was written"
    );

    // Carol (owner of beta) cannot mark alpha's alert read.
    let refused = post_empty(server, &read_path(alpha_alert), Some(&carol_cookie)).await;
    assert_eq!(refused.status, StatusCode::NOT_FOUND, "{}", refused.text);
    assert_eq!(
        read_rows(pool, alpha_alert, carol).await,
        0,
        "no read row was written"
    );

    // An alert that does not exist at all is a 404 too.
    let refused = post_empty(server, &read_path(Uuid::now_v7()), Some(&bob_cookie)).await;
    assert_eq!(refused.status, StatusCode::NOT_FOUND, "{}", refused.text);

    // A member of the alert's project (Alice, the owner) can mark it read.
    let alice_cookie = sign_in(server, "alice").await;
    let allowed = post_empty(server, &read_path(alpha_alert), Some(&alice_cookie)).await;
    assert_eq!(allowed.status, StatusCode::NO_CONTENT, "{}", allowed.text);
}

#[tokio::test]
async fn mark_read_accepts_a_resolved_alert_in_the_callers_project() {
    let Some(server) = TestServer::start().await else {
        eprintln!("notifications_tests: no test Postgres");
        return;
    };
    let server = &server;
    let pool = server.pool();
    let alice = create_user(&server.state, "alice").await;
    let alpha = create_project(pool, alice, "alpha").await;
    let vm = create_resource(pool, alpha, "alpha-1").await;
    let alert = raise_alert(pool, alpha, vm, "vm_stopped", "alpha-1 stopped").await;
    let cookie = sign_in(server, "alice").await;
    alerts::resolve(pool, alert).await.expect("resolve");

    // The scoping rule is project membership, not feed state: a resolved
    // alert of the caller's project can still be marked read (harmless,
    // idempotent per-user state).
    let marked = post_empty(server, &read_path(alert), Some(&cookie)).await;
    assert_eq!(marked.status, StatusCode::NO_CONTENT, "{}", marked.text);
    assert_eq!(read_rows(pool, alert, alice).await, 1);
}
