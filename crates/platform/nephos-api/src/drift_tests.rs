//! Tests for `GET /api/admin/drift`: the admin-only drift report over the
//! audit log's `drift.detected` / `drift.repaired` rows.
//!
//! Every test runs over a fresh, migrated test database and returns early
//! when no test PostgreSQL is reachable (the harness prints why).

use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use nephos_store::audit::{self, ActorKind, NewAuditEntry, Outcome};
use nephos_store::users::{self, NewUser};
use nephos_store::{Database, TestDatabase};
use serde_json::{Value, json};
use tower::ServiceExt as _;
use uuid::Uuid;

use crate::AppState;
use crate::auth::hash;
use crate::drift::DRIFT_PATH;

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

async fn create_user(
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

async fn sign_in(server: &TestServer, username: &str, password: &str) -> String {
    let response = server
        .send(
            Request::builder()
                .method(Method::POST)
                .uri("/api/auth/login")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({ "username": username, "password": password }))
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

/// Records one drift audit row the way the engine does (system actor).
async fn seed_drift_row(
    pool: &sqlx::PgPool,
    action: &str,
    project_id: Option<Uuid>,
    target_id: Option<Uuid>,
    detail: Value,
) -> i64 {
    audit::record(
        pool,
        &NewAuditEntry {
            actor_kind: ActorKind::System,
            actor_id: None,
            actor_name: "nephos-engine".into(),
            project_id,
            action: action.into(),
            target_kind: Some(
                if detail.get("zone_id").is_some() {
                    "sdn_zone"
                } else {
                    "virtual_machine"
                }
                .into(),
            ),
            target_id,
            operation_id: None,
            outcome: Outcome::Ok,
            source_ip: None,
            detail: Some(detail),
        },
    )
    .await
    .expect("record drift row")
}

fn finding_detail(vmid: i32, name: &str) -> Value {
    json!({ "drift_kind": "missing", "vmid": vmid, "name": name })
}

fn repair_detail(vmid: i32, name: &str, repair: &str) -> Value {
    json!({
        "drift_kind": "changed",
        "repair": repair,
        "vmid": vmid,
        "name": name,
        "proxmox_name": format!("{name}-renamed"),
    })
}

#[tokio::test]
async fn anonymous_caller_returns_401() {
    let Some(server) = TestServer::start().await else {
        eprintln!("drift_tests: no test Postgres");
        return;
    };
    let response = get(&server, DRIFT_PATH, None).await;
    assert_eq!(
        response.status,
        StatusCode::UNAUTHORIZED,
        "{}",
        response.text
    );
}

#[tokio::test]
async fn non_admin_returns_403() {
    let Some(server) = TestServer::start().await else {
        eprintln!("drift_tests: no test Postgres");
        return;
    };
    let server = &server;
    let _user = create_user(&server.state, "member", PASSWORD, false).await;
    let cookie = sign_in(server, "member", PASSWORD).await;

    let response = get(server, DRIFT_PATH, Some(&cookie)).await;
    assert_eq!(response.status, StatusCode::FORBIDDEN, "{}", response.text);
}

#[tokio::test]
async fn admin_sees_findings_and_repairs_newest_first() {
    let Some(server) = TestServer::start().await else {
        eprintln!("drift_tests: no test Postgres");
        return;
    };
    let server = &server;
    let pool = server.pool();
    let _admin = create_user(&server.state, "admin", PASSWORD, true).await;
    let cookie = sign_in(server, "admin", PASSWORD).await;

    let project = Uuid::now_v7();
    let target = Uuid::now_v7();
    // Two findings and one repair, inserted in this order (the report must
    // answer them newest first).
    seed_drift_row(
        pool,
        "drift.detected",
        Some(project),
        Some(target),
        finding_detail(101, "web-1"),
    )
    .await;
    seed_drift_row(
        pool,
        "drift.repaired",
        Some(project),
        Some(target),
        repair_detail(101, "web-1", "re-apply"),
    )
    .await;
    seed_drift_row(
        pool,
        "drift.detected",
        None,
        None,
        json!({ "drift_kind": "extra", "vmid": 202, "name": "rogue-1", "node": "node-1" }),
    )
    .await;
    seed_drift_row(
        pool,
        "drift.detected",
        Some(project),
        Some(target),
        json!({
            "drift_kind": "changed",
            "zone_id": "nxvpc1",
            "differing_fields": ["controller", "exitnodes-primary"],
        }),
    )
    .await;
    // An unrelated audit row must never show up in the report.
    seed_drift_row(pool, "vm.create", Some(project), Some(target), json!({})).await;

    let response = get(server, DRIFT_PATH, Some(&cookie)).await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text);
    let body = response.json();

    let findings = body["findings"].as_array().expect("findings array");
    assert_eq!(findings.len(), 3, "only drift.detected rows: {}", body);
    // Newest first: the `extra` finding was recorded before the zone.
    assert_eq!(findings[1]["kind"], "extra");
    assert_eq!(findings[1]["vmid"], 202);
    assert_eq!(findings[1]["name"], "rogue-1");
    assert_eq!(findings[1]["node"], "node-1");
    assert_eq!(findings[1]["project_id"], Value::Null);
    assert_eq!(findings[2]["kind"], "missing");
    assert_eq!(findings[2]["vmid"], 101);
    assert_eq!(findings[2]["name"], "web-1");
    assert_eq!(findings[2]["project_id"], project.to_string());
    assert!(findings[1]["at"].as_str().is_some(), "the time is RFC 3339");

    assert_eq!(findings[0]["kind"], "changed");
    assert_eq!(findings[0]["zone_id"], "nxvpc1");
    assert_eq!(
        findings[0]["differing_fields"],
        json!(["controller", "exitnodes-primary"])
    );
    assert_eq!(findings[0]["vmid"], Value::Null);
    assert_eq!(findings[0]["project_id"], project.to_string());

    let repairs = body["repairs"].as_array().expect("repairs array");
    assert_eq!(repairs.len(), 1, "only drift.repaired rows: {}", body);
    assert_eq!(repairs[0]["kind"], "changed");
    assert_eq!(repairs[0]["repair"], "re-apply");
    assert_eq!(repairs[0]["vmid"], 101);
    assert_eq!(repairs[0]["name"], "web-1");
    assert_eq!(repairs[0]["proxmox_name"], "web-1-renamed");
}

#[tokio::test]
async fn the_report_is_bounded_by_the_limit() {
    let Some(server) = TestServer::start().await else {
        eprintln!("drift_tests: no test Postgres");
        return;
    };
    let server = &server;
    let pool = server.pool();
    let _admin = create_user(&server.state, "admin", PASSWORD, true).await;
    let cookie = sign_in(server, "admin", PASSWORD).await;

    for vmid in [1, 2, 3] {
        seed_drift_row(
            pool,
            "drift.detected",
            None,
            None,
            finding_detail(vmid, &format!("web-{vmid}")),
        )
        .await;
    }

    // The limit bounds each list; the newest rows come first.
    let response = get(server, &format!("{DRIFT_PATH}?limit=2"), Some(&cookie)).await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text);
    let findings = response.json()["findings"]
        .as_array()
        .expect("findings array")
        .clone();
    assert_eq!(findings.len(), 2);
    assert_eq!(findings[0]["vmid"], 3, "newest first");
    assert_eq!(findings[1]["vmid"], 2);

    // A zero limit is clamped up to one row, not an error and not empty.
    let response = get(server, &format!("{DRIFT_PATH}?limit=0"), Some(&cookie)).await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text);
    assert_eq!(
        response.json()["findings"].as_array().expect("array").len(),
        1
    );
}

#[tokio::test]
async fn the_report_exposes_only_the_drift_fields() {
    let Some(server) = TestServer::start().await else {
        eprintln!("drift_tests: no test Postgres");
        return;
    };
    let server = &server;
    let pool = server.pool();
    let _admin = create_user(&server.state, "admin", PASSWORD, true).await;
    let cookie = sign_in(server, "admin", PASSWORD).await;

    // A detail with extra keys and a row with a source IP: the report must
    // drop everything the drift views do not name.
    seed_drift_row(
        pool,
        "drift.detected",
        None,
        None,
        json!({
            "drift_kind": "missing",
            "vmid": 303,
            "name": "web-3",
            "internal_note": "TOPSECRET-NOTE",
        }),
    )
    .await;
    let id = audit::record(
        pool,
        &NewAuditEntry {
            actor_kind: ActorKind::System,
            actor_id: None,
            actor_name: "nephos-engine".into(),
            project_id: None,
            action: "drift.detected".into(),
            target_kind: Some("virtual_machine".into()),
            target_id: None,
            operation_id: None,
            outcome: Outcome::Ok,
            source_ip: Some("10.99.99.99".parse().expect("ip")),
            detail: Some(json!({ "drift_kind": "changed", "vmid": 304, "name": "web-4" })),
        },
    )
    .await
    .expect("record row");
    assert!(id > 0);

    let response = get(server, DRIFT_PATH, Some(&cookie)).await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text);
    let body = response.text;
    assert!(
        !body.contains("TOPSECRET-NOTE"),
        "extra detail keys are dropped"
    );
    assert!(!body.contains("10.99.99.99"), "the source IP never leaves");
    assert!(!body.contains("actor_name"), "the actor never leaves");

    let findings = body.parse::<Value>().expect("JSON")["findings"]
        .as_array()
        .expect("findings array")
        .clone();
    assert_eq!(findings.len(), 2);
    let mut keys: Vec<&str> = findings[1]
        .as_object()
        .expect("finding object")
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    let mut expected = [
        "id",
        "at",
        "kind",
        "vmid",
        "name",
        "proxmox_name",
        "node",
        "project_id",
    ];
    expected.sort_unstable();
    assert_eq!(keys, expected, "exactly the documented fields");
}
