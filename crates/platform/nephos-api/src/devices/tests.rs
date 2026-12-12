//! Tests for the device access routes (#789): only administrators reach the
//! admin routes, and the check runs before any mutation; a grant gives one
//! project the device; a second holder is refused `409` with no row; grant
//! and revoke are idempotent; a project lists only the devices it may use,
//! and a non-member receives `404`. They go through the real router and a
//! fresh database, and return early when no test PostgreSQL is reachable.

use std::sync::atomic::{AtomicU64, Ordering};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use nephos_store::{
    Database, TestDatabase,
    users::{self, NewSession, NewUser},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use time::{Duration, OffsetDateTime};
use tower::ServiceExt as _;
use uuid::Uuid;

use super::*;

/// Makes usernames unique within the process (one test may create several).
static USER_SEQ: AtomicU64 = AtomicU64::new(0);
/// Makes host names unique within the process (`hosts.name` is unique).
static HOST_SEQ: AtomicU64 = AtomicU64::new(0);

struct TestServer {
    state: AppState,
    _database: TestDatabase,
}

impl TestServer {
    async fn start() -> Option<Self> {
        let database = TestDatabase::new().await.ok()?;
        let db = Database::connect(database.url()).await.ok()?;
        let state = AppState::new(db);
        Some(Self {
            state,
            _database: database,
        })
    }

    fn app(&self) -> Router {
        crate::router(self.state.clone())
    }

    fn pool(&self) -> &sqlx::PgPool {
        self.state.db().pool()
    }

    /// A signed-in user and their session token, created directly.
    async fn user(&self, admin: bool) -> (Uuid, String) {
        let username = format!("devices{}", USER_SEQ.fetch_add(1, Ordering::Relaxed));
        let user = users::create(
            self.pool(),
            None,
            &NewUser {
                username: username.clone(),
                first_name: "Test".to_owned(),
                last_name: "Person".to_owned(),
                email: None,
                is_admin: admin,
                password_hash: None,
                must_change: false,
            },
        )
        .await
        .expect("user");
        let token = format!("devices-{username}-session");
        users::create_session(
            self.pool(),
            &NewSession {
                token_hash: &Sha256::digest(token.as_bytes()),
                user_id: user.id,
                source_ip: None,
                user_agent: None,
                expires_at: OffsetDateTime::now_utc() + Duration::hours(1),
            },
            "password",
            None,
        )
        .await
        .expect("session");
        (user.id, token)
    }

    /// A host row; devices hang off it.
    async fn host(&self) -> Uuid {
        let name = format!("node-{}", HOST_SEQ.fetch_add(1, Ordering::Relaxed));
        sqlx::query_scalar(
            "insert into hosts (name, pve_node, cpu_threads, memory_mib) \
             values ($1, $1, 16, 32768) returning id",
        )
        .bind(name)
        .fetch_one(self.pool())
        .await
        .expect("host")
    }

    /// A project row; the name check wants a DNS-like label.
    async fn project(&self, name: &str) -> Uuid {
        sqlx::query_scalar("insert into projects (name) values ($1) returning id")
            .bind(name)
            .fetch_one(self.pool())
            .await
            .expect("project")
    }

    /// Adds the user to the project with a fixed role (ACC-01).
    async fn member(&self, project: Uuid, user: Uuid) {
        sqlx::query(
            "insert into project_members (project_id, user_id, role) \
             values ($1, $2, 'viewer'::project_role)",
        )
        .bind(project)
        .bind(user)
        .execute(self.pool())
        .await
        .expect("member");
    }

    /// A device row fixture: straight insert, independent of the routes.
    async fn device(&self, mapping: &str) -> Uuid {
        let host_id = self.host().await;
        sqlx::query_scalar(
            "insert into devices (host_id, pve_mapping, kind, name) \
             values ($1, $2, 'gpu', $2) returning id",
        )
        .bind(host_id)
        .bind(mapping)
        .fetch_one(self.pool())
        .await
        .expect("device")
    }

    /// Every `project_device_access` row, as (device, project) pairs.
    async fn access_rows(&self) -> Vec<(Uuid, Uuid)> {
        sqlx::query_as(
            "select device_id, project_id from project_device_access order by device_id, project_id",
        )
        .fetch_all(self.pool())
        .await
        .expect("access rows")
    }

    /// How many `devices` rows exist.
    async fn device_count(&self) -> i64 {
        sqlx::query_scalar("select count(*) from devices")
            .fetch_one(self.pool())
            .await
            .expect("device count")
    }

    async fn send(
        &self,
        method: Method,
        path: &str,
        token: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut builder = Request::builder().method(method).uri(path);
        if let Some(token) = token {
            builder = builder.header(header::COOKIE, format!("__Host-nephos={token}"));
        }
        if body.is_some() {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
        }
        let body = Body::from(body.map(|value| value.to_string()).unwrap_or_default());
        let response = self
            .app()
            .oneshot(builder.body(body).expect("request"))
            .await
            .expect("response");
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 64 * 1024)
            .await
            .expect("body");
        if bytes.is_empty() {
            return (status, Value::Null);
        }
        let body = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
        (status, body)
    }

    async fn get(&self, path: &str, token: Option<&str>) -> (StatusCode, Value) {
        self.send(Method::GET, path, token, None).await
    }
}

fn access_url(device: Uuid) -> String {
    format!("/api/admin/devices/{device}/access")
}

fn revoke_url(device: Uuid, project: Uuid) -> String {
    format!("/api/admin/devices/{device}/access/{project}")
}

#[tokio::test]
async fn anonymous_calls_are_refused() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let device = server.device("usb0").await;
    let project = server.project("alpha").await;

    for (method, path) in [
        (Method::GET, ADMIN_DEVICES_PATH.to_owned()),
        (Method::POST, ADMIN_DEVICES_PATH.to_owned()),
        (Method::PUT, access_url(device)),
        (Method::DELETE, revoke_url(device, project)),
        (Method::GET, format!("/api/projects/{project}/devices")),
    ] {
        let label = format!("{method} {path}");
        let (status, _) = server.send(method, &path, None, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{label}");
    }
}

#[tokio::test]
async fn non_admin_gets_403_with_zero_side_effects() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (_, token) = server.user(false).await;
    let device = server.device("usb0").await;
    let project = server.project("alpha").await;
    let devices_before = server.device_count().await;
    // A grant that exists, so the refused revoke below has something to
    // leave alone.
    sqlx::query("insert into project_device_access (device_id, project_id) values ($1, $2)")
        .bind(device)
        .bind(project)
        .execute(server.pool())
        .await
        .expect("fixture grant");

    let (status, _) = server
        .send(Method::GET, ADMIN_DEVICES_PATH, Some(&token), None)
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = server
        .send(
            Method::POST,
            ADMIN_DEVICES_PATH,
            Some(&token),
            Some(json!({"host_id": Uuid::now_v7(), "pve_mapping": "usb1", "kind": "usb", "name": "x"})),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = server
        .send(
            Method::PUT,
            &access_url(device),
            Some(&token),
            Some(json!({"project_id": project})),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = server
        .send(
            Method::DELETE,
            &revoke_url(device, project),
            Some(&token),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Nothing changed anywhere: no new device, the fixture grant intact.
    assert_eq!(server.device_count().await, devices_before);
    assert_eq!(server.access_rows().await, vec![(device, project)]);
}

#[tokio::test]
async fn admin_grants_the_device_to_one_project() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (_, token) = server.user(true).await;
    let device = server.device("pci_0000:06:00.0").await;
    let project = server.project("alpha").await;

    let (status, body) = server
        .send(
            Method::PUT,
            &access_url(device),
            Some(&token),
            Some(json!({"project_id": project})),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["id"], device.to_string());
    assert_eq!(body["holder_project_id"], project.to_string());
    assert_eq!(body["holder_project_name"], "alpha");
    assert_eq!(body["pve_mapping"], "pci_0000:06:00.0");
    assert_eq!(body["kind"], "gpu");
    assert!(body["vm_id"].is_null());
    assert_eq!(server.access_rows().await, vec![(device, project)]);
}

#[tokio::test]
async fn second_holder_is_refused_with_no_row() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (_, token) = server.user(true).await;
    let device = server.device("usb0").await;
    let project_a = server.project("alpha").await;
    let project_b = server.project("beta").await;

    let (status, _) = server
        .send(
            Method::PUT,
            &access_url(device),
            Some(&token),
            Some(json!({"project_id": project_a})),
        )
        .await;
    assert_eq!(status, StatusCode::OK);

    // DEV-02: one holder at a time. The second grant is refused...
    let (status, body) = server
        .send(
            Method::PUT,
            &access_url(device),
            Some(&token),
            Some(json!({"project_id": project_b})),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        body["error"],
        "the device is already granted to another project"
    );
    // ...and leaves no row: project B holds nothing, project A still holds.
    assert_eq!(server.access_rows().await, vec![(device, project_a)]);
}

#[tokio::test]
async fn grant_to_the_same_project_twice_is_idempotent() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (_, token) = server.user(true).await;
    let device = server.device("usb0").await;
    let project = server.project("alpha").await;

    for _ in 0..2 {
        let (status, body) = server
            .send(
                Method::PUT,
                &access_url(device),
                Some(&token),
                Some(json!({"project_id": project})),
            )
            .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["holder_project_id"], project.to_string());
    }
    assert_eq!(server.access_rows().await, vec![(device, project)]);
}

#[tokio::test]
async fn revoke_removes_the_grant_and_is_idempotent() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (_, token) = server.user(true).await;
    let device = server.device("usb0").await;
    let project = server.project("alpha").await;

    server
        .send(
            Method::PUT,
            &access_url(device),
            Some(&token),
            Some(json!({"project_id": project})),
        )
        .await;
    let (status, _) = server
        .send(
            Method::DELETE,
            &revoke_url(device, project),
            Some(&token),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(server.access_rows().await.is_empty());

    // Revoking again, and revoking a grant that was never there, still
    // answer 204 and change nothing.
    let (status, _) = server
        .send(
            Method::DELETE,
            &revoke_url(device, project),
            Some(&token),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = server
        .send(
            Method::DELETE,
            &revoke_url(Uuid::now_v7(), project),
            Some(&token),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn grant_refuses_unknown_ids_and_a_deleting_project() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (_, token) = server.user(true).await;
    let device = server.device("usb0").await;
    let project = server.project("alpha").await;
    let deleting = server.project("gamma").await;
    sqlx::query("update projects set deleting_at = now() where id = $1")
        .bind(deleting)
        .execute(server.pool())
        .await
        .expect("mark deleting");

    let (status, _) = server
        .send(
            Method::PUT,
            &access_url(Uuid::now_v7()),
            Some(&token),
            Some(json!({"project_id": project})),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = server
        .send(
            Method::PUT,
            &access_url(device),
            Some(&token),
            Some(json!({"project_id": Uuid::now_v7()})),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = server
        .send(
            Method::PUT,
            &access_url(device),
            Some(&token),
            Some(json!({"project_id": deleting})),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(server.access_rows().await.is_empty());
}

#[tokio::test]
async fn register_is_idempotent_and_lists() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (_, token) = server.user(true).await;
    let host_id = server.host().await;
    let body = json!({"host_id": host_id, "pve_mapping": "pci_0000:06:00.0", "kind": "pci", "name": "GPU"});

    let (status, created) = server
        .send(
            Method::POST,
            ADMIN_DEVICES_PATH,
            Some(&token),
            Some(body.clone()),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(created["pve_mapping"], "pci_0000:06:00.0");
    assert_eq!(created["kind"], "pci");
    assert!(created["holder_project_id"].is_null());
    assert_eq!(server.device_count().await, 1);

    // The same registration again: the stored device comes back.
    let (status, again) = server
        .send(Method::POST, ADMIN_DEVICES_PATH, Some(&token), Some(body))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(again["id"], created["id"]);
    assert_eq!(server.device_count().await, 1);

    // The same mapping with different values: refused, nothing overwritten.
    let changed = json!({"host_id": host_id, "pve_mapping": "pci_0000:06:00.0", "kind": "usb", "name": "other"});
    let (status, _) = server
        .send(
            Method::POST,
            ADMIN_DEVICES_PATH,
            Some(&token),
            Some(changed),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);

    // An unknown host and an empty mapping are refused.
    let unknown_host =
        json!({"host_id": Uuid::now_v7(), "pve_mapping": "usb9", "kind": "usb", "name": "x"});
    let (status, _) = server
        .send(
            Method::POST,
            ADMIN_DEVICES_PATH,
            Some(&token),
            Some(unknown_host),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let empty = json!({"host_id": host_id, "pve_mapping": "  ", "kind": "usb", "name": "x"});
    let (status, _) = server
        .send(Method::POST, ADMIN_DEVICES_PATH, Some(&token), Some(empty))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(server.device_count().await, 1);

    // The listing shows the device.
    let (status, list) = server.get(ADMIN_DEVICES_PATH, Some(&token)).await;
    assert_eq!(status, StatusCode::OK);
    let devices = list.as_array().expect("a list");
    assert_eq!(devices.len(), 1);
    assert_eq!(devices[0]["id"], created["id"]);
    assert!(devices[0]["holder_project_id"].is_null());
}

#[tokio::test]
async fn project_members_list_only_their_devices() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (_, admin_token) = server.user(true).await;
    let (member_id, member_token) = server.user(false).await;
    let (_, outsider_token) = server.user(false).await;
    let project_a = server.project("alpha").await;
    let project_b = server.project("beta").await;
    server.member(project_a, member_id).await;

    let held = server.device("usb0").await;
    let free = server.device("pci_0000:05:00.0").await;
    for (device, project) in [(held, project_a)] {
        let (status, _) = server
            .send(
                Method::PUT,
                &access_url(device),
                Some(&admin_token),
                Some(json!({"project_id": project})),
            )
            .await;
        assert_eq!(status, StatusCode::OK);
    }
    let url_a = format!("/api/projects/{project_a}/devices");
    let url_b = format!("/api/projects/{project_b}/devices");

    // A member sees the devices the project may use (DEV-03).
    let (status, body) = server.get(&url_a, Some(&member_token)).await;
    assert_eq!(status, StatusCode::OK);
    let devices = body.as_array().expect("a list");
    assert_eq!(devices.len(), 1);
    assert_eq!(devices[0]["id"], held.to_string());
    assert_eq!(devices[0]["holder_project_id"], project_a.to_string());
    let _ = free;

    // A non-member receives 404: the project's existence stays hidden.
    let (status, _) = server.get(&url_a, Some(&outsider_token)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // A project without grants lists nothing; an admin sees the grants too.
    let (status, body) = server.get(&url_b, Some(&admin_token)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body.as_array().expect("a list").len(), 0);
}
