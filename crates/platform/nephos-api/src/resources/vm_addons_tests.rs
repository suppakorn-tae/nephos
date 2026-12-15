//! Tests for the VM add-on read: each add-on carries a newer-version note
//! when a newer stable version is cached, and none when it is up to date,
//! newer than the cache, or has no cached rows. They go through the real
//! router and a fresh database, and return early when no test PostgreSQL is
//! reachable.

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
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

struct TestServer {
    state: AppState,
    _database: TestDatabase,
}

impl TestServer {
    async fn start() -> Option<Self> {
        let database = TestDatabase::new().await.ok()?;
        let db = Database::connect(database.url()).await.ok()?;
        nephos_prov_addon::seed_builtins(db.pool()).await.ok()?;
        Some(Self {
            state: AppState::new(db),
            _database: database,
        })
    }

    fn pool(&self) -> &sqlx::PgPool {
        self.state.db().pool()
    }

    /// A signed-in user and their session token.
    async fn user(&self, username: &str) -> (Uuid, String) {
        let user = users::create(
            self.pool(),
            None,
            &NewUser {
                username: username.to_owned(),
                first_name: "Test".to_owned(),
                last_name: "Person".to_owned(),
                email: None,
                is_admin: false,
                password_hash: None,
                must_change: false,
            },
        )
        .await
        .expect("user");
        let token = format!("vm-addons-{username}-session");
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

    /// A project with `member` as its member, and one Virtual Machine in it
    /// (other references are not enforced; the guest tests' pattern).
    async fn project_with_vm(&self, member: Uuid) -> (Uuid, Uuid) {
        let (project, vm) = (Uuid::now_v7(), Uuid::now_v7());
        sqlx::query("insert into projects (id, name) values ($1, 'demo')")
            .bind(project)
            .execute(self.pool())
            .await
            .expect("project");
        sqlx::query(
            "insert into project_members (project_id, user_id, role) \
             values ($1, $2, 'member'::project_role)",
        )
        .bind(project)
        .bind(member)
        .execute(self.pool())
        .await
        .expect("member");
        let mut tx = self.pool().begin().await.expect("tx");
        sqlx::query("set local session_replication_role = replica")
            .execute(&mut *tx)
            .await
            .expect("relax");
        sqlx::query(
            "insert into resources (id, project_id, kind, name) values ($1, $2, 'vm', 'web')",
        )
        .bind(vm)
        .bind(project)
        .execute(&mut *tx)
        .await
        .expect("resource");
        sqlx::query(
            "insert into virtual_machines (id, vmid, subnet_id, image_build_id, vcpu, \
             memory_mib, boot_disk_gib, boot_storage_class_id, mac_address, login_user, \
             power_state, serial_console) \
             values ($1, 10101, uuidv7(), uuidv7(), 1, 512, 10, uuidv7(), \
             '02:00:00:00:00:01'::macaddr, 'ubuntu', 'running'::vm_power_state, true)",
        )
        .bind(vm)
        .execute(&mut *tx)
        .await
        .expect("vm");
        tx.commit().await.expect("commit");
        (project, vm)
    }

    /// Installs `name` at `version` on `vm`, with the cached offers `cache`
    /// as `(tag, version)` pairs.
    async fn addon(&self, vm: Uuid, name: &str, version: &str, cache: &[(&str, &str)]) {
        let id: Uuid = sqlx::query_scalar("select id from addons where name = $1")
            .bind(name)
            .fetch_one(self.pool())
            .await
            .expect("addon");
        for (tag, offered) in cache {
            sqlx::query("insert into addon_versions (addon_id, tag, version) values ($1, $2, $3)")
                .bind(id)
                .bind(tag)
                .bind(offered)
                .execute(self.pool())
                .await
                .expect("cache");
        }
        sqlx::query(
            "insert into vm_addons (vm_id, addon_id, version, tag, status) \
             values ($1, $2, $3, 'latest', 'installed')",
        )
        .bind(vm)
        .bind(id)
        .bind(version)
        .execute(self.pool())
        .await
        .expect("vm addon");
    }

    async fn get(&self, path: &str, token: Option<&str>) -> (StatusCode, Value) {
        let mut builder = Request::builder().uri(path);
        if let Some(token) = token {
            builder = builder.header(header::COOKIE, format!("__Host-nephos={token}"));
        }
        let app: Router = crate::router(self.state.clone());
        let response = app
            .oneshot(builder.body(Body::empty()).expect("request"))
            .await
            .expect("response");
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 64 * 1024)
            .await
            .expect("body");
        let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, body)
    }
}

#[tokio::test]
async fn newer_versions_are_flagged_only_when_the_cache_is_ahead() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (member, token) = server.user("member").await;
    let (project, vm) = server.project_with_vm(member).await;
    // Older installed: flagged.
    server
        .addon(
            vm,
            "go",
            "1.25.9",
            &[("latest", "1.25.10"), ("1.25.10", "1.25.10")],
        )
        .await;
    // Same version: not flagged.
    server
        .addon(
            vm,
            "rust",
            "1.92.0",
            &[("latest", "1.92.0"), ("1.92.0", "1.92.0")],
        )
        .await;
    // No cached rows: not flagged.
    server.addon(vm, "python", "3.14.2", &[]).await;
    // Installed newer than the cache: not flagged.
    server
        .addon(
            vm,
            "docker",
            "29.9.0",
            &[("latest", "29.1.3"), ("29.1.3", "29.1.3")],
        )
        .await;

    let path = format!("/api/projects/{project}/vm/{vm}/addons");
    let (status, body) = server.get(&path, Some(&token)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let rows = body.as_array().expect("array");
    let seen: Vec<_> = rows
        .iter()
        .map(|row| {
            (
                row["name"].as_str(),
                row["version"].as_str(),
                row["newer_version"].as_str(),
            )
        })
        .collect();
    assert_eq!(
        seen,
        [
            (Some("docker"), Some("29.9.0"), None),
            (Some("go"), Some("1.25.9"), Some("1.25.10")),
            (Some("python"), Some("3.14.2"), None),
            (Some("rust"), Some("1.92.0"), None),
        ]
    );
    assert_eq!(rows[1]["status"], json!("installed"));
    // `newer_version` is present as an explicit null, not omitted.
    assert!(rows[0].get("newer_version").is_some_and(Value::is_null));
}

#[tokio::test]
async fn a_vm_without_add_ons_is_an_empty_list() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (member, token) = server.user("member").await;
    let (project, vm) = server.project_with_vm(member).await;
    let path = format!("/api/projects/{project}/vm/{vm}/addons");
    let (status, body) = server.get(&path, Some(&token)).await;
    assert_eq!((status, body), (StatusCode::OK, json!([])));
}

#[tokio::test]
async fn strangers_and_unknown_vms_are_refused() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (member, token) = server.user("member").await;
    let (_, outsider) = server.user("outsider").await;
    let (project, vm) = server.project_with_vm(member).await;
    let path = format!("/api/projects/{project}/vm/{vm}/addons");
    assert_eq!(server.get(&path, None).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(
        server.get(&path, Some(&outsider)).await.0,
        StatusCode::NOT_FOUND
    );
    let unknown = format!("/api/projects/{project}/vm/{}/addons", Uuid::now_v7());
    assert_eq!(
        server.get(&unknown, Some(&token)).await.0,
        StatusCode::NOT_FOUND
    );
}
