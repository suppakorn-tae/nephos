//! Tests for the console route: who may open a console, and when Proxmox is
//! (not) asked. They go through the real router and a fresh database, and
//! return early when no test PostgreSQL is reachable.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, Request, StatusCode, header};
use futures::future::BoxFuture;
use nephos_store::users::{self, NewUser};
use nephos_store::{Database, TestDatabase};
use serde_json::json;
use tower::ServiceExt as _;
use uuid::Uuid;

use super::*;
use crate::auth::{LOGIN_PATH, hash};

fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
    let mut map = HeaderMap::new();
    for (name, value) in pairs {
        map.insert(
            header::HeaderName::from_bytes(name.as_bytes()).expect("name"),
            HeaderValue::from_str(value).expect("value"),
        );
    }
    map
}

#[test]
fn only_the_dashboards_own_origin_may_open_a_console() {
    let host = "cloud.example.com";
    // Not a browser: no Origin.
    assert!(origin_allowed(&headers(&[("host", host)]), None));
    // Same origin, either scheme, any case.
    assert!(origin_allowed(
        &headers(&[("host", host), ("origin", "https://cloud.example.com")]),
        None
    ));
    assert!(origin_allowed(
        &headers(&[("host", host), ("origin", "https://Cloud.Example.com")]),
        None
    ));
    // Behind a proxy that rewrites Host, the public URL is the truth.
    assert!(origin_allowed(
        &headers(&[
            ("host", "10.0.0.5:8080"),
            ("origin", "https://cloud.example.com")
        ]),
        Some("https://cloud.example.com/")
    ));
    // Other sites, `null`, other ports and junk are refused.
    for origin in [
        "https://evil.example.net",
        "null",
        "https://cloud.example.com:8443",
        "https://cloud.example.com.evil.net",
        "ftp://cloud.example.com",
        "cloud.example.com",
    ] {
        assert!(
            !origin_allowed(&headers(&[("host", host), ("origin", origin)]), None),
            "{origin}"
        );
    }
}

/// A backend that counts how often it is asked and always fails.
#[derive(Default)]
struct CountingBackend(Arc<AtomicUsize>);

impl ConsoleBackend for CountingBackend {
    fn open(
        &self,
        _vmid: u32,
        _kind: ConsoleKind,
    ) -> BoxFuture<'_, Result<Upstream, BackendError>> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Err(BackendError("no proxmox in tests".to_owned())) })
    }
}

struct TestServer {
    state: AppState,
    _database: TestDatabase,
}

impl TestServer {
    async fn start() -> Option<Self> {
        let database = TestDatabase::new().await.ok()?;
        let db = Database::connect(database.url()).await.ok()?;
        Some(Self {
            state: AppState::new(db),
            _database: database,
        })
    }

    fn app(&self) -> Router {
        crate::router(self.state.clone())
    }

    async fn get(&self, path: &str, token: Option<&str>, extra: &[(&str, &str)]) -> StatusCode {
        self.get_response(path, token, extra).await.status()
    }

    async fn get_response(
        &self,
        path: &str,
        token: Option<&str>,
        extra: &[(&str, &str)],
    ) -> Response {
        let mut builder = Request::builder().uri(path);
        if let Some(token) = token {
            builder = builder.header(header::COOKIE, format!("__Host-nephos={token}"));
        }
        for (name, value) in extra {
            builder = builder.header(*name, *value);
        }
        let request = builder.body(Body::empty()).expect("request");
        self.app().oneshot(request).await.expect("response")
    }

    /// A signed-in user and their session token.
    async fn user(&self, username: &str) -> (Uuid, String) {
        let user = users::create(
            self.state.db().pool(),
            None,
            &NewUser {
                username: username.to_owned(),
                first_name: "Test".to_owned(),
                last_name: "Person".to_owned(),
                email: None,
                is_admin: false,
                password_hash: Some(hash("correct horse battery").expect("hash")),
                must_change: false,
            },
        )
        .await
        .expect("user");
        let body = serde_json::to_vec(&json!({
            "username": username, "password": "correct horse battery"
        }))
        .expect("json");
        let request = Request::builder()
            .method("POST")
            .uri(LOGIN_PATH)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body))
            .expect("request");
        let response = self.app().oneshot(request).await.expect("response");
        assert_eq!(response.status(), StatusCode::OK);
        let cookie = response.headers()[header::SET_COOKIE]
            .to_str()
            .expect("cookie");
        let token = cookie
            .split(';')
            .next()
            .and_then(|p| p.split_once('='))
            .expect("pair")
            .1;
        (user.id, token.to_owned())
    }

    async fn project(&self, members: &[(Uuid, &str)]) -> Uuid {
        let id = Uuid::now_v7();
        sqlx::query("insert into projects (id, name) values ($1, 'demo')")
            .bind(id)
            .execute(self.state.db().pool())
            .await
            .expect("project");
        for (user, role) in members {
            sqlx::query(
                "insert into project_members (project_id, user_id, role) values ($1, $2, $3::project_role)",
            )
            .bind(id)
            .bind(user)
            .bind(role)
            .execute(self.state.db().pool())
            .await
            .expect("member");
        }
        id
    }

    /// A Virtual Machine row; its other references are not the point here,
    /// so they are not enforced.
    async fn vm(&self, project: Uuid, vmid: i32, power: &str, serial: bool) -> Uuid {
        let id = Uuid::now_v7();
        let mut tx = self.state.db().pool().begin().await.expect("tx");
        sqlx::query("set local session_replication_role = replica")
            .execute(&mut *tx)
            .await
            .expect("relax");
        sqlx::query("insert into resources (id, project_id, kind, name) values ($1, $2, 'vm', $3)")
            .bind(id)
            .bind(project)
            .bind(format!("vm-{vmid}"))
            .execute(&mut *tx)
            .await
            .expect("resource");
        sqlx::query(
            "insert into virtual_machines (id, vmid, subnet_id, image_build_id, vcpu, memory_mib, \
             boot_disk_gib, boot_storage_class_id, mac_address, login_user, power_state, serial_console) \
             values ($1, $2, uuidv7(), uuidv7(), 1, 512, 10, uuidv7(), \
             ('02:00:00:00:00:' || lpad(to_hex($2 % 256), 2, '0'))::macaddr, 'ubuntu', $3::vm_power_state, $4)",
        )
        .bind(id)
        .bind(vmid)
        .bind(power)
        .bind(serial)
        .execute(&mut *tx)
        .await
        .expect("vm");
        tx.commit().await.expect("commit");
        id
    }
}

#[tokio::test]
async fn nobody_gets_in_without_the_right_role() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (owner, owner_token) = server.user("owner").await;
    let (member, member_token) = server.user("member").await;
    let (viewer, viewer_token) = server.user("viewer").await;
    let (_, stranger_token) = server.user("stranger").await;
    let project = server
        .project(&[(owner, "owner"), (member, "member"), (viewer, "viewer")])
        .await;
    let running = server.vm(project, 10_001, "running", true).await;
    let path = |vm: Uuid| format!("/console/{vm}");

    // No session: 401, whatever the Virtual Machine.
    assert_eq!(
        server.get(&path(running), None, &[]).await,
        StatusCode::UNAUTHORIZED
    );
    // Not a member: the same 404 as a Virtual Machine that does not exist.
    assert_eq!(
        server.get(&path(running), Some(&stranger_token), &[]).await,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        server
            .get(&path(Uuid::now_v7()), Some(&owner_token), &[])
            .await,
        StatusCode::NOT_FOUND
    );
    // A Viewer cannot type into a console: refused.
    assert_eq!(
        server.get(&path(running), Some(&viewer_token), &[]).await,
        StatusCode::FORBIDDEN
    );
    // Members and owners pass every check; with no backend installed the
    // route says the console is not set up (and nothing was upgraded).
    for token in [&member_token, &owner_token] {
        assert_eq!(
            server.get(&path(running), Some(token), &[]).await,
            StatusCode::SERVICE_UNAVAILABLE
        );
    }
}

#[tokio::test]
async fn console_in_deleting_project_is_409() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (owner, token) = server.user("owner").await;
    let project = server.project(&[(owner, "owner")]).await;
    let vm = server.vm(project, 10_001, "running", true).await;
    sqlx::query("update projects set deleting_at = now() where id = $1")
        .bind(project)
        .execute(server.state.db().pool())
        .await
        .expect("mark project for deletion");

    for kind in ["serial", "graphical"] {
        let response = server
            .get_response(&format!("/console/{vm}?kind={kind}"), Some(&token), &[])
            .await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body = axum::body::to_bytes(response.into_body(), 1024)
            .await
            .expect("body");
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&body).expect("JSON"),
            json!({ "error": "the project is being deleted" })
        );
    }
}

#[tokio::test]
async fn console_viewer_is_still_403() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (owner, _) = server.user("owner").await;
    let (viewer, token) = server.user("viewer").await;
    let project = server
        .project(&[(owner, "owner"), (viewer, "viewer")])
        .await;
    let vm = server.vm(project, 10_001, "running", true).await;
    let response = server
        .get_response(&format!("/console/{vm}"), Some(&token), &[])
        .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let body = axum::body::to_bytes(response.into_body(), 1024)
        .await
        .expect("body");
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&body).expect("JSON"),
        json!({ "error": "the console takes input, which Viewers cannot give; ask a project member to open it" })
    );
}

#[tokio::test]
async fn state_and_origin_checks_come_before_proxmox() {
    let Some(mut server) = TestServer::start().await else {
        return;
    };
    let calls = Arc::new(AtomicUsize::new(0));
    server.state = server
        .state
        .clone()
        .with_console(Arc::new(CountingBackend(calls.clone())));
    let (owner, token) = server.user("owner").await;
    let project = server.project(&[(owner, "owner")]).await;
    let stopped = server.vm(project, 10_001, "stopped", true).await;
    let no_serial = server.vm(project, 10_002, "running", false).await;
    let running = server.vm(project, 10_003, "running", true).await;

    // Stopped: start it first.
    assert_eq!(
        server
            .get(&format!("/console/{stopped}"), Some(&token), &[])
            .await,
        StatusCode::CONFLICT
    );
    // No serial port: serial is refused, graphical is the default.
    assert_eq!(
        server
            .get(
                &format!("/console/{no_serial}?kind=serial"),
                Some(&token),
                &[]
            )
            .await,
        StatusCode::CONFLICT
    );
    // Another origin: refused before anything else.
    assert_eq!(
        server
            .get(
                &format!("/console/{running}"),
                Some(&token),
                &[
                    ("host", "cloud.example.com"),
                    ("origin", "https://evil.example.net")
                ]
            )
            .await,
        StatusCode::FORBIDDEN
    );
    // A plain GET that is not a WebSocket upgrade is refused before Proxmox
    // is asked for a ticket.
    let status = server
        .get(&format!("/console/{running}"), Some(&token), &[])
        .await;
    assert!(status.is_client_error(), "{status}");
    assert_eq!(calls.load(Ordering::SeqCst), 0, "no ticket was requested");
}
