//! Tests for the VM add-on read: each add-on carries a newer-version note
//! when a newer stable version is cached, and none when it is up to date,
//! newer than the cache, or has no cached rows. They go through the real
//! router and a fresh database, and return early when no test PostgreSQL is
//! reachable.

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

    /// Posts a JSON body and returns status and parsed body.
    async fn post(&self, path: &str, token: Option<&str>, body: Value) -> (StatusCode, Value) {
        let mut builder = Request::builder().method(Method::POST).uri(path);
        if let Some(token) = token {
            builder = builder.header(header::COOKIE, format!("__Host-nephos={token}"));
        }
        builder = builder.header(header::CONTENT_TYPE, "application/json");
        let app: Router = crate::router(self.state.clone());
        let response = app
            .oneshot(
                builder
                    .body(Body::from(serde_json::to_vec(&body).unwrap()))
                    .expect("request"),
            )
            .await
            .expect("response");
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 64 * 1024)
            .await
            .expect("body");
        let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, body)
    }

    /// A catalog add-on named `name` with a cached `version`/`tag` pair. Uses
    /// `ON CONFLICT DO NOTHING` so the seeded built-ins don't conflict.
    async fn catalog_addon(&self, name: &str, version: &str, tag: &str) -> Uuid {
        let id: Option<Uuid> = sqlx::query_scalar(
            "insert into addons (name, display_name, manifest, enabled, default_tag) \
             values ($1, $1, $2, true, $3) on conflict (name) do nothing returning id",
        )
        .bind(name)
        .bind(
            json!({"name": name, "category": "tool", "scripts": {"debian": {"install": "echo install", "verify": null}},"version": {"static": {"versions": [{"version": version, "tag": tag, "preferred": true}]}},"requires": []}),
        )
        .bind(tag)
        .fetch_optional(self.pool())
        .await
        .expect("catalog addon");
        match id {
            Some(id) => {
                // Cache the version row too.
                sqlx::query("insert into addon_versions (addon_id, tag, version) values ($1, $2, $3) on conflict do nothing")
                    .bind(id)
                    .bind(tag)
                    .bind(version)
                    .execute(self.pool())
                    .await
                    .expect("cache version");
                id
            }
            None => sqlx::query_scalar("select id from addons where name = $1")
                .bind(name)
                .fetch_one(self.pool())
                .await
                .expect("existing addon"),
        }
    }

    /// Seeds a full image build and points `vm` at it so planner validation passes.
    async fn seed_full_build(&self, vm: Uuid) -> Uuid {
        let release: Uuid = sqlx::query_scalar(
            "insert into image_releases (distro, release, display_name, offered) \
             values ('debian', '12', 'Debian 12', true) returning id",
        )
        .fetch_one(self.pool())
        .await
        .expect("insert release");
        let build: Uuid = sqlx::query_scalar(
            "insert into image_builds (release_id, serial, reason, test_result) \
             values ($1, '1', 'manual', 'full') returning id",
        )
        .bind(release)
        .fetch_one(self.pool())
        .await
        .expect("insert build");
        sqlx::query("update virtual_machines set image_build_id = $1 where id = $2")
            .bind(build)
            .bind(vm)
            .execute(self.pool())
            .await
            .expect("point vm at build");
        build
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

#[tokio::test]
async fn install_add_on_on_running_vm_returns_202_and_queues_job() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (member, token) = server.user("member").await;
    let (project, vm) = server.project_with_vm(member).await;
    server.seed_full_build(vm).await;
    let addon = server.catalog_addon("install-go", "1.25.9", "latest").await;

    let path = format!("/api/projects/{project}/vm/{vm}/addons");
    let (status, body) = server
        .post(&path, Some(&token), json!({"addons": [{"id": addon}]}))
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{}", body);
    let job_id = body["job_id"].as_str().expect("job id").to_owned();

    // Rows were inserted with delivery = 'agent' and status = pending.
    let rows: Vec<(String, String)> =
        sqlx::query_as("select status::text, delivery from vm_addons where vm_id = $1")
            .bind(vm)
            .fetch_all(server.pool())
            .await
            .expect("vm_addons rows");
    assert_eq!(rows, vec![("pending".to_owned(), "agent".to_owned())]);

    // A job exists with the addon install type and the VM's dedupe key.
    let found: Option<(String, String)> =
        sqlx::query_as("select job_type, dedupe_key from jobs where id = $1")
            .bind(Uuid::parse_str(&job_id).unwrap())
            .fetch_optional(server.pool())
            .await
            .expect("job row");
    assert_eq!(
        found,
        Some((
            "vm_addon_install".to_owned(),
            format!("vm_addon_install:{vm}")
        ))
    );
}

#[tokio::test]
async fn install_add_on_refuses_unknown_add_on_with_422() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (member, token) = server.user("member").await;
    let (project, vm) = server.project_with_vm(member).await;
    server.seed_full_build(vm).await;

    let path = format!("/api/projects/{project}/vm/{vm}/addons");
    let (status, body) = server
        .post(
            &path,
            Some(&token),
            json!({"addons": [{"id": Uuid::now_v7()}]}),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{}", body);
    assert!(
        body["error"].as_str().unwrap().contains("unknown add-on"),
        "{}",
        body
    );
    // Nothing was inserted.
    let count: i64 = sqlx::query_scalar("select count(*) from vm_addons where vm_id = $1")
        .bind(vm)
        .fetch_one(server.pool())
        .await
        .expect("count");
    assert_eq!(count, 0);
}

#[tokio::test]
async fn non_member_gets_404_on_install() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (_member, _token) = server.user("member").await;
    let (_, outsider) = server.user("outsider").await;
    let (project, vm) = server.project_with_vm(_member).await;
    server.seed_full_build(vm).await;
    let addon = server.catalog_addon("install-go", "1.25.9", "latest").await;

    let path = format!("/api/projects/{project}/vm/{vm}/addons");
    let (status, _) = server
        .post(&path, Some(&outsider), json!({"addons": [{"id": addon}]}))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn unknown_vm_gets_404_on_install() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (member, token) = server.user("member").await;
    let (project, _) = server.project_with_vm(member).await;

    let path = format!("/api/projects/{project}/vm/{}/addons", Uuid::now_v7());
    let (status, _) = server
        .post(&path, Some(&token), json!({"addons": []}))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn vm_not_running_gets_409_on_install() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (member, _token) = server.user("member").await;
    let (project, vm) = server.project_with_vm(member).await;
    server.seed_full_build(vm).await;
    let addon = server.catalog_addon("install-go", "1.25.9", "latest").await;

    // Put the VM in a stopped state.
    sqlx::query("update virtual_machines set power_state = 'stopped' where id = $1")
        .bind(vm)
        .execute(server.pool())
        .await
        .expect("stop vm");

    let path = format!("/api/projects/{project}/vm/{vm}/addons");
    let (status, body) = server
        .post(&path, Some(&_token), json!({"addons": [{"id": addon}]}))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{}", body);
}

#[tokio::test]
async fn repeated_install_request_reuses_the_same_job() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (member, token) = server.user("member").await;
    let (project, vm) = server.project_with_vm(member).await;
    server.seed_full_build(vm).await;
    let addon = server.catalog_addon("install-go", "1.25.9", "latest").await;

    let path = format!("/api/projects/{project}/vm/{vm}/addons");
    let (status1, body1) = server
        .post(&path, Some(&token), json!({"addons": [{"id": addon}]}))
        .await;
    assert_eq!(status1, StatusCode::ACCEPTED, "{}", body1);
    let job_id1 = body1["job_id"].as_str().expect("job id").to_owned();

    // A second request with the same selection returns the same job id.
    let (status2, body2) = server
        .post(&path, Some(&token), json!({"addons": [{"id": addon}]}))
        .await;
    assert_eq!(status2, StatusCode::ACCEPTED, "{}", body2);
    let job_id2 = body2["job_id"].as_str().expect("job id").to_owned();
    assert_eq!(job_id1, job_id2);

    // Only one job exists for this VM.
    let count: i64 = sqlx::query_scalar("select count(*) from jobs where dedupe_key = $1")
        .bind(format!("vm_addon_install:{vm}"))
        .fetch_one(server.pool())
        .await
        .expect("count");
    assert_eq!(count, 1);
}

#[tokio::test]
async fn viewer_cannot_install_add_ons() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (member, _token) = server.user("member").await;
    let (viewer, viewer_token) = server.user("viewer").await;
    let (project, vm) = server.project_with_vm(member).await;
    // Add the viewer to the project.
    sqlx::query(
        "insert into project_members (project_id, user_id, role) values ($1, $2, 'viewer'::project_role)",
    )
    .bind(project)
    .bind(viewer)
    .execute(server.pool())
    .await
    .expect("add viewer");
    server.seed_full_build(vm).await;
    let addon = server.catalog_addon("install-go", "1.25.9", "latest").await;

    let path = format!("/api/projects/{project}/vm/{vm}/addons");
    let (status, body) = server
        .post(
            &path,
            Some(&viewer_token),
            json!({"addons": [{"id": addon}]}),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{}", body);

    // No job or row was created.
    let job_count: i64 = sqlx::query_scalar("select count(*) from jobs where dedupe_key = $1")
        .bind(format!("vm_addon_install:{vm}"))
        .fetch_one(server.pool())
        .await
        .expect("count");
    assert_eq!(job_count, 0);
    let row_count: i64 = sqlx::query_scalar("select count(*) from vm_addons where vm_id = $1")
        .bind(vm)
        .fetch_one(server.pool())
        .await
        .expect("count");
    assert_eq!(row_count, 0);
}

#[tokio::test]
async fn different_add_on_on_completed_agent_row_inserts_new_row() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (member, token) = server.user("member").await;
    let (project, vm) = server.project_with_vm(member).await;
    server.seed_full_build(vm).await;
    let addon_a = server.catalog_addon("install-go", "1.25.9", "latest").await;
    let addon_b = server
        .catalog_addon("install-rust", "1.72.0", "stable")
        .await;

    let path = format!("/api/projects/{project}/vm/{vm}/addons");
    let (status1, body1) = server
        .post(&path, Some(&token), json!({"addons": [{"id": addon_a}]}))
        .await;
    assert_eq!(status1, StatusCode::ACCEPTED, "{}", body1);
    let job_id1 = body1["job_id"].as_str().expect("job id").to_owned();
    let _unused1 = &job_id1;

    // Mark the first row as completed (installed).
    sqlx::query("update vm_addons set status = 'installed', finished_at = now() where vm_id = $1")
        .bind(vm)
        .execute(server.pool())
        .await
        .expect("mark installed");

    // A second POST with a different add-on inserts a new row and queues a new job.
    let (status2, body2) = server
        .post(&path, Some(&token), json!({"addons": [{"id": addon_b}]}))
        .await;
    assert_eq!(status2, StatusCode::ACCEPTED, "{}", body2);
    let job_id2 = body2["job_id"].as_str().expect("job id").to_owned();

    // A job id is always returned (the existing job if still queued, or a new one).
    assert!(!job_id2.is_empty());

    // Both rows exist now.
    let rows: Vec<(Uuid, String, String)> = sqlx::query_as(
        "select addon_id, status::text, delivery from vm_addons where vm_id = $1 order by addon_id",
    )
    .bind(vm)
    .fetch_all(server.pool())
    .await
    .expect("vm_addons rows");
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().any(|(aid, status, delivery)| {
        *aid == addon_a && status == "installed" && delivery == "agent"
    }));
    assert!(rows.iter().any(|(aid, status, delivery)| {
        *aid == addon_b && status == "pending" && delivery == "agent"
    }));
}

#[tokio::test]
async fn repeat_pending_selection_no_duplicate_rows_or_job() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (member, token) = server.user("member").await;
    let (project, vm) = server.project_with_vm(member).await;
    server.seed_full_build(vm).await;
    let addon = server.catalog_addon("install-go", "1.25.9", "latest").await;

    let path = format!("/api/projects/{project}/vm/{vm}/addons");
    let (status1, body1) = server
        .post(&path, Some(&token), json!({"addons": [{"id": addon}]}))
        .await;
    assert_eq!(status1, StatusCode::ACCEPTED, "{}", body1);
    let job_id1 = body1["job_id"].as_str().expect("job id").to_owned();

    // A second request with the same pending selection returns the same job id,
    // with no duplicate rows and no second job.
    let (status2, body2) = server
        .post(&path, Some(&token), json!({"addons": [{"id": addon}]}))
        .await;
    assert_eq!(status2, StatusCode::ACCEPTED, "{}", body2);
    let job_id2 = body2["job_id"].as_str().expect("job id").to_owned();
    assert_eq!(job_id1, job_id2);

    let row_count: i64 = sqlx::query_scalar("select count(*) from vm_addons where vm_id = $1")
        .bind(vm)
        .fetch_one(server.pool())
        .await
        .expect("count");
    assert_eq!(row_count, 1);
    let job_count: i64 = sqlx::query_scalar("select count(*) from jobs where dedupe_key = $1")
        .bind(format!("vm_addon_install:{vm}"))
        .fetch_one(server.pool())
        .await
        .expect("count");
    assert_eq!(job_count, 1);
}

#[tokio::test]
async fn unknown_add_on_on_vm_with_existing_agent_row_is_422() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (member, token) = server.user("member").await;
    let (project, vm) = server.project_with_vm(member).await;
    server.seed_full_build(vm).await;
    let addon_a = server.catalog_addon("install-go", "1.25.9", "latest").await;

    let path = format!("/api/projects/{project}/vm/{vm}/addons");
    let (status1, _) = server
        .post(&path, Some(&token), json!({"addons": [{"id": addon_a}]}))
        .await;
    assert_eq!(status1, StatusCode::ACCEPTED, "first POST must be accepted");

    // A POST with an unknown add-on on the same VM is still 422.
    let (status2, body2) = server
        .post(
            &path,
            Some(&token),
            json!({"addons": [{"id": Uuid::now_v7()}]}),
        )
        .await;
    assert_eq!(status2, StatusCode::UNPROCESSABLE_ENTITY, "{}", body2);
    assert!(
        body2["error"].as_str().unwrap().contains("unknown add-on"),
        "{}",
        body2
    );

    // No new row or job was created by the failed request.
    let row_count: i64 = sqlx::query_scalar("select count(*) from vm_addons where vm_id = $1")
        .bind(vm)
        .fetch_one(server.pool())
        .await
        .expect("count");
    assert_eq!(row_count, 1);
    let job_count: i64 = sqlx::query_scalar("select count(*) from jobs where dedupe_key = $1")
        .bind(format!("vm_addon_install:{vm}"))
        .fetch_one(server.pool())
        .await
        .expect("count");
    assert_eq!(job_count, 1);
}
