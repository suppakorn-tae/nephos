//! End-to-end tests of the generic resource routes through the real router and a real
//! database, with a fake kind spec writer.
//!
//! Each test starts its own server over a fresh database and returns early
//! when no test PostgreSQL is reachable (the harness prints why).

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use nephos_store::users::{self, NewUser};
use nephos_store::{Database, TestDatabase};
use serde_json::{Value, json};
use sqlx;
use tower::ServiceExt as _;
use uuid::Uuid;

use std::sync::Arc;

use async_trait::async_trait;
use sqlx::{PgConnection, PgPool};

use super::{KindSpecStore, KindSpecs, SpecError, SubnetSpecStore, VmSpecStore, VpcSpecStore};
use crate::AppState;
use crate::auth::{LOGIN_PATH, hash};

/// A running API router with its own fresh, migrated database.
struct TestServer {
    app: Router,
    state: AppState,
    _database: TestDatabase,
}

impl TestServer {
    async fn start() -> Option<Self> {
        Self::start_with(|_| Arc::new(FakeVm)).await
    }

    /// A server whose `vm` store is the real [`VmSpecStore`].
    async fn start_real() -> Option<Self> {
        Self::start_with(|pool| Arc::new(VmSpecStore::new(pool.clone()))).await
    }

    async fn start_with(vm: impl FnOnce(&PgPool) -> Arc<dyn KindSpecStore>) -> Option<Self> {
        Self::start_with_specs(move |pool| KindSpecs::new().with(vm(pool))).await
    }

    /// A server with the given spec stores (like `main.rs` wires them).
    async fn start_with_specs(specs: impl FnOnce(&PgPool) -> KindSpecs) -> Option<Self> {
        let database = TestDatabase::new().await.ok()?;
        let db = Database::connect(database.url()).await.ok()?;
        let kind_specs = specs(db.pool());
        let state = AppState::new(db).with_kind_specs(kind_specs);
        let app = crate::router(state.clone());
        Some(Self {
            app,
            state,
            _database: database,
        })
    }

    /// A server with the real `vm`, `vpc` and `subnet` spec stores (#188).
    async fn start_net() -> Option<Self> {
        Self::start_with_specs(|pool| {
            KindSpecs::new()
                .with(Arc::new(VmSpecStore::new(pool.clone())))
                .with(Arc::new(VpcSpecStore::new(pool.clone())))
                .with(Arc::new(SubnetSpecStore::new(pool.clone())))
        })
        .await
    }

    fn pool(&self) -> &sqlx::PgPool {
        self.state.db().pool()
    }

    async fn send(&self, request: Request<Body>) -> TestResponse {
        let response = self.app.clone().oneshot(request).await.expect("response");
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .expect("body");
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

    fn set_cookie(&self) -> Option<String> {
        self.headers
            .get(header::SET_COOKIE)?
            .to_str()
            .ok()
            .map(str::to_owned)
    }
}

const COOKIE: &str = "__Host-nephos";

fn request(method: Method, path: &str, body: Option<&Value>, token: Option<&str>) -> Request<Body> {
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

async fn post_json(
    server: &TestServer,
    path: &str,
    body: Value,
    token: Option<&str>,
) -> TestResponse {
    server
        .send(request(Method::POST, path, Some(&body), token))
        .await
}

async fn get_json(server: &TestServer, path: &str, token: Option<&str>) -> TestResponse {
    server.send(request(Method::GET, path, None, token)).await
}

async fn patch_json(
    server: &TestServer,
    path: &str,
    body: Value,
    token: Option<&str>,
) -> TestResponse {
    server
        .send(request(Method::PATCH, path, Some(&body), token))
        .await
}

async fn delete_json(server: &TestServer, path: &str, token: Option<&str>) -> TestResponse {
    server
        .send(request(Method::DELETE, path, None, token))
        .await
}

async fn create_user(state: &AppState, username: &str, is_admin: bool) -> users::User {
    let password_hash = hash("correct horse battery").expect("hash a password");
    users::create(
        state.db().pool(),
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
    .expect("create user")
}

async fn sign_in(server: &TestServer, username: &str, password: &str) -> String {
    let response = post_json(
        server,
        LOGIN_PATH,
        json!({ "username": username, "password": password }),
        None,
    )
    .await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text);
    let cookie = response.set_cookie().expect("a session cookie");
    let pair = cookie.split(';').next().expect("a cookie pair");
    let (_, value) = pair.split_once('=').expect("a cookie value");
    value.to_owned()
}

/// A fresh signed-in user and their session token.
async fn signed_in(server: &TestServer, username: &str, is_admin: bool) -> (users::User, String) {
    let user = create_user(&server.state, username, is_admin).await;
    let token = sign_in(server, username, "correct horse battery").await;
    (user, token)
}

/// A spec writer that keeps the spec in a scratch table.
struct FakeVm;

#[async_trait]
impl KindSpecStore for FakeVm {
    fn kind(&self) -> &str {
        "vm"
    }

    async fn validate(
        &self,
        _pool: &PgPool,
        _project_id: Uuid,
        new: &Value,
        _old: Option<&Value>,
    ) -> Result<(), SpecError> {
        if new["vcpu"].as_u64().is_none_or(|v| v == 0) {
            return Err(SpecError::Invalid {
                reason: "vCPUs must be at least 1".to_owned(),
                hint: None,
            });
        }
        Ok(())
    }

    async fn insert(
        &self,
        conn: &mut PgConnection,
        id: Uuid,
        spec: &Value,
    ) -> Result<(), SpecError> {
        sqlx::query(
            "create table if not exists fake_specs (id uuid primary key, spec jsonb not null)",
        )
        .execute(&mut *conn)
        .await?;
        sqlx::query("insert into fake_specs values ($1, $2)")
            .bind(id)
            .bind(spec)
            .execute(&mut *conn)
            .await?;
        Ok(())
    }

    async fn update(
        &self,
        conn: &mut PgConnection,
        id: Uuid,
        spec: &Value,
    ) -> Result<(), SpecError> {
        sqlx::query("update fake_specs set spec = $2 where id = $1")
            .bind(id)
            .bind(spec)
            .execute(&mut *conn)
            .await?;
        Ok(())
    }

    async fn read(&self, pool: &PgPool, id: Uuid) -> Result<Option<Value>, SpecError> {
        let row: Option<(Value,)> = sqlx::query_as("select spec from fake_specs where id = $1")
            .bind(id)
            .fetch_optional(pool)
            .await?;
        Ok(row.map(|(v,)| v))
    }
}

async fn project(server: &TestServer, token: &str) -> Uuid {
    let r = post_json(
        server,
        "/api/projects",
        json!({ "name": "alpha" }),
        Some(token),
    )
    .await;
    r.json()["id"].as_str().expect("id").parse().expect("uuid")
}

fn uuid_of(v: &Value, key: &str) -> Uuid {
    v[key].as_str().expect("an id").parse().expect("a uuid")
}

#[tokio::test]
async fn kinds_list_hides_owned_only_and_marks_writable() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (_u, token) = signed_in(&server, "tae", false).await;
    let r = get_json(&server, "/api/kinds", Some(&token)).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let kinds = r.json();
    let kinds = kinds.as_array().expect("array");
    assert!(kinds.iter().all(|k| k["kind"] != "gateway"));
    let vm = kinds.iter().find(|k| k["kind"] == "vm").expect("vm");
    assert_eq!(vm["writable"], true);
    let vpc = kinds.iter().find(|k| k["kind"] == "vpc").expect("vpc");
    assert_eq!(vpc["writable"], false);
    assert_eq!(
        get_json(&server, "/api/kinds", None).await.status,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn create_update_rename_delete_with_operations() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (_u, token) = signed_in(&server, "tae", false).await;
    let p = project(&server, &token).await;
    let base = format!("/api/projects/{p}/vm");

    // Create answers 202 with an operation that is queued at generation 1.
    let r = post_json(
        &server,
        &base,
        json!({"name": "web", "spec": {"vcpu": 2}}),
        Some(&token),
    )
    .await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
    let rid = uuid_of(&r.json(), "resource_id");
    let op = uuid_of(&r.json(), "operation_id");
    let o = get_json(&server, &format!("/api/operations/{op}"), Some(&token)).await;
    assert_eq!(o.status, StatusCode::OK, "{}", o.text);
    assert_eq!(o.json()["action"], "create");
    assert_eq!(o.json()["status"], "queued");
    assert_eq!(o.json()["target_generation"], 1);
    assert_eq!(o.json()["steps"], json!([]));

    // A reconcile job is queued once.
    let (jobs,): (i64,) = sqlx::query_as("select count(*) from jobs where resource_id = $1")
        .bind(rid)
        .fetch_one(server.pool())
        .await
        .expect("count");
    assert_eq!(jobs, 1);

    // The name is unique per project and kind.
    let dup = post_json(
        &server,
        &base,
        json!({"name": "web", "spec": {"vcpu": 1}}),
        Some(&token),
    )
    .await;
    assert_eq!(dup.status, StatusCode::CONFLICT, "{}", dup.text);

    // Get and list show the spec and the resource.
    let g = get_json(&server, &format!("{base}/{rid}"), Some(&token)).await;
    assert_eq!(g.status, StatusCode::OK, "{}", g.text);
    assert_eq!(g.json()["spec"]["vcpu"], 2);
    assert_eq!(g.json()["generation"], 1);
    let l = get_json(&server, &base, Some(&token)).await;
    assert_eq!(l.json().as_array().expect("array").len(), 1);

    // Rename: 200, no operation, generation untouched.
    let rn = patch_json(
        &server,
        &format!("{base}/{rid}"),
        json!({"name": "web2"}),
        Some(&token),
    )
    .await;
    assert_eq!(rn.status, StatusCode::OK, "{}", rn.text);
    assert!(rn.json()["operation_id"].is_null());
    let g = get_json(&server, &format!("{base}/{rid}"), Some(&token)).await;
    assert_eq!(g.json()["name"], "web2");
    assert_eq!(g.json()["generation"], 1);

    // Spec change: 202, generation 2, an update operation.
    let up = patch_json(
        &server,
        &format!("{base}/{rid}"),
        json!({"spec": {"vcpu": 4}}),
        Some(&token),
    )
    .await;
    assert_eq!(up.status, StatusCode::ACCEPTED, "{}", up.text);
    let g = get_json(&server, &format!("{base}/{rid}"), Some(&token)).await;
    assert_eq!(g.json()["generation"], 2);
    assert_eq!(g.json()["spec"]["vcpu"], 4);
    let op2 = uuid_of(&up.json(), "operation_id");
    let o = get_json(&server, &format!("/api/operations/{op2}"), Some(&token)).await;
    assert_eq!(o.json()["action"], "update");
    assert_eq!(o.json()["target_generation"], 2);

    // An invalid spec is refused before anything is saved.
    let bad = patch_json(
        &server,
        &format!("{base}/{rid}"),
        json!({"spec": {"vcpu": 0}}),
        Some(&token),
    )
    .await;
    assert_eq!(bad.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", bad.text);

    // Delete is idempotent: the second call returns the first operation.
    let d1 = delete_json(&server, &format!("{base}/{rid}"), Some(&token)).await;
    assert_eq!(d1.status, StatusCode::ACCEPTED, "{}", d1.text);
    let d2 = delete_json(&server, &format!("{base}/{rid}"), Some(&token)).await;
    assert_eq!(d1.json()["operation_id"], d2.json()["operation_id"]);
    let g = get_json(&server, &format!("{base}/{rid}"), Some(&token)).await;
    assert_eq!(g.json()["phase"], "deleting");
    let late = patch_json(
        &server,
        &format!("{base}/{rid}"),
        json!({"name": "x"}),
        Some(&token),
    )
    .await;
    assert_eq!(late.status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn roles_kinds_and_unwritable_kinds() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (_owner, owner_token) = signed_in(&server, "owner", false).await;
    let (_other, other_token) = signed_in(&server, "other", false).await;
    let p = project(&server, &owner_token).await;
    let base = format!("/api/projects/{p}/vm");

    // A non-member sees 404 everywhere.
    assert_eq!(
        get_json(&server, &base, Some(&other_token)).await.status,
        StatusCode::NOT_FOUND
    );
    let r = post_json(
        &server,
        &base,
        json!({"spec": {"vcpu": 1}}),
        Some(&other_token),
    )
    .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);

    // An empty name is generated; the operation is hidden from non-members.
    let r = post_json(
        &server,
        &base,
        json!({"spec": {"vcpu": 1}}),
        Some(&owner_token),
    )
    .await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
    let op = uuid_of(&r.json(), "operation_id");
    let path = format!("/api/operations/{op}");
    assert_eq!(
        get_json(&server, &path, Some(&other_token)).await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get_json(&server, &path, Some(&owner_token)).await.status,
        StatusCode::OK
    );

    // Unknown, owned-only and unwritable kinds.
    for kind in ["nope", "gateway"] {
        let r = get_json(
            &server,
            &format!("/api/projects/{p}/{kind}"),
            Some(&owner_token),
        )
        .await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{kind}");
    }
    let r = post_json(
        &server,
        &format!("/api/projects/{p}/vpc"),
        json!({"spec": {}}),
        Some(&owner_token),
    )
    .await;
    assert_eq!(r.status, StatusCode::NOT_IMPLEMENTED, "{}", r.text);
    let r = get_json(
        &server,
        &format!("/api/projects/{p}/vpc"),
        Some(&owner_token),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
}

#[tokio::test]
async fn parent_must_live_in_the_same_project() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (_u, token) = signed_in(&server, "tae", false).await;
    let a = project(&server, &token).await;
    let r = post_json(
        &server,
        "/api/projects",
        json!({"name": "beta"}),
        Some(&token),
    )
    .await;
    let b: Uuid = uuid_of(&r.json(), "id");
    let in_b = post_json(
        &server,
        &format!("/api/projects/{b}/vm"),
        json!({"spec": {"vcpu": 1}}),
        Some(&token),
    )
    .await;
    let parent_b = uuid_of(&in_b.json(), "resource_id");
    let base = format!("/api/projects/{a}/vm");

    // A parent of another project, and one that does not exist: 422, not 500.
    for parent in [parent_b, Uuid::now_v7()] {
        let r = post_json(
            &server,
            &base,
            json!({"spec": {"vcpu": 1}, "parent_id": parent}),
            Some(&token),
        )
        .await;
        assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.text);
    }
    // A parent in the same project works; a deleting one is refused.
    let ok = post_json(&server, &base, json!({"spec": {"vcpu": 1}}), Some(&token)).await;
    let parent_a = uuid_of(&ok.json(), "resource_id");
    let r = post_json(
        &server,
        &base,
        json!({"spec": {"vcpu": 1}, "parent_id": parent_a}),
        Some(&token),
    )
    .await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
    delete_json(&server, &format!("{base}/{parent_a}"), Some(&token)).await;
    let r = post_json(
        &server,
        &base,
        json!({"spec": {"vcpu": 1}, "parent_id": parent_a}),
        Some(&token),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.text);
}

#[tokio::test]
async fn concurrent_deletes_share_one_operation() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (_u, token) = signed_in(&server, "tae", false).await;
    let p = project(&server, &token).await;
    let base = format!("/api/projects/{p}/vm");
    let r = post_json(&server, &base, json!({"spec": {"vcpu": 1}}), Some(&token)).await;
    let rid = uuid_of(&r.json(), "resource_id");
    let path = format!("{base}/{rid}");
    let (a, b, c) = tokio::join!(
        delete_json(&server, &path, Some(&token)),
        delete_json(&server, &path, Some(&token)),
        delete_json(&server, &path, Some(&token)),
    );
    for r in [&a, &b, &c] {
        assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
        assert_eq!(r.json()["operation_id"], a.json()["operation_id"]);
    }
    let (n,): (i64,) = sqlx::query_as(
        "select count(*) from operations where resource_id = $1 and action = 'delete'",
    )
    .bind(rid)
    .fetch_one(server.pool())
    .await
    .expect("count");
    assert_eq!(n, 1);
}

#[tokio::test]
async fn viewers_cannot_write_and_empty_patch_is_refused() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (_o, owner) = signed_in(&server, "owner", false).await;
    let (viewer, viewer_token) = signed_in(&server, "viewer", false).await;
    let p = project(&server, &owner).await;
    sqlx::query(
        "insert into project_members (project_id, user_id, role) values ($1, $2, 'viewer')",
    )
    .bind(p)
    .bind(viewer.id)
    .execute(server.pool())
    .await
    .expect("add viewer");
    let base = format!("/api/projects/{p}/vm");
    let r = post_json(&server, &base, json!({"spec": {"vcpu": 1}}), Some(&owner)).await;
    let path = format!("{base}/{}", uuid_of(&r.json(), "resource_id"));

    let c = post_json(
        &server,
        &base,
        json!({"spec": {"vcpu": 1}}),
        Some(&viewer_token),
    )
    .await;
    assert_eq!(c.status, StatusCode::FORBIDDEN);
    let u = patch_json(&server, &path, json!({"name": "x"}), Some(&viewer_token)).await;
    assert_eq!(u.status, StatusCode::FORBIDDEN);
    let d = delete_json(&server, &path, Some(&viewer_token)).await;
    assert_eq!(d.status, StatusCode::FORBIDDEN);
    assert_eq!(
        get_json(&server, &path, Some(&viewer_token)).await.status,
        StatusCode::OK
    );

    let e = patch_json(&server, &path, json!({}), Some(&owner)).await;
    assert_eq!(e.status, StatusCode::BAD_REQUEST, "{}", e.text);
}

#[tokio::test]
async fn admin_on_a_missing_project_gets_404() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (_a, token) = signed_in(&server, "root", true).await;
    let r = post_json(
        &server,
        &format!("/api/projects/{}/vm", Uuid::now_v7()),
        json!({"spec": {"vcpu": 1}}),
        Some(&token),
    )
    .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "{}", r.text);
}

/// What a VM spec points at: a subnet, a finished image build and a storage class.
struct VmWorld {
    subnet: Uuid,
    build: Uuid,
    class: Uuid,
}

async fn seed_vm_world(pool: &PgPool, project: Uuid) -> VmWorld {
    let vpc = Uuid::now_v7();
    let subnet = Uuid::now_v7();
    for (id, kind, name) in [(vpc, "vpc", "net"), (subnet, "subnet", "sub")] {
        sqlx::query("insert into resources (id, project_id, kind, name) values ($1, $2, $3, $4)")
            .bind(id)
            .bind(project)
            .bind(kind)
            .bind(name)
            .execute(pool)
            .await
            .expect("insert resource");
    }
    sqlx::query(
        "insert into vpcs (id, kind, vrf_vni, sdn_zone) values ($1, 'vpc', 1000, 'nxtest01')",
    )
    .bind(vpc)
    .execute(pool)
    .await
    .expect("insert vpc");
    sqlx::query(
        "insert into subnets (id, kind, vpc_id, cidr, vni, vnet_id) \
         values ($1, 'subnet', $2, '172.16.5.0/24', 1001, 'nxsub001')",
    )
    .bind(subnet)
    .bind(vpc)
    .execute(pool)
    .await
    .expect("insert subnet");
    let release: Uuid = sqlx::query_scalar(
        "insert into image_releases (distro, release, display_name, offered) \
         values ('debian', '12', 'Debian 12', true) returning id",
    )
    .fetch_one(pool)
    .await
    .expect("insert release");
    let build: Uuid = sqlx::query_scalar(
        "insert into image_builds (release_id, serial, reason, test_result) \
         values ($1, '1', 'manual', 'full') returning id",
    )
    .bind(release)
    .fetch_one(pool)
    .await
    .expect("insert build");
    let class: Uuid =
        sqlx::query_scalar("insert into storage_classes (name) values ('flex') returning id")
            .fetch_one(pool)
            .await
            .expect("insert class");
    VmWorld {
        subnet,
        build,
        class,
    }
}

fn vm_body(world: &VmWorld) -> Value {
    json!({
        "name": "web",
        "spec": {
            "image_build_id": world.build,
            "subnet_id": world.subnet,
            "vcpu": 2,
            "memory_mib": 2048,
            "boot_disk_gib": 20,
            "boot_storage_class_id": world.class,
            "login_user": "debian",
        }
    })
}

#[tokio::test]
async fn real_vm_store_creates_row_and_patches_desired_power() {
    let Some(server) = TestServer::start_real().await else {
        return;
    };
    let (_u, token) = signed_in(&server, "tae", false).await;
    let p = project(&server, &token).await;
    let world = seed_vm_world(server.pool(), p).await;
    let base = format!("/api/projects/{p}/vm");

    // Create writes the virtual_machines row (with defaults) and an operation.
    let r = post_json(&server, &base, vm_body(&world), Some(&token)).await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
    let rid = uuid_of(&r.json(), "resource_id");
    let op = uuid_of(&r.json(), "operation_id");
    let (vmid, power, vcpu): (i32, String, i16) =
        sqlx::query_as("select vmid, desired_power, vcpu from virtual_machines where id = $1")
            .bind(rid)
            .fetch_one(server.pool())
            .await
            .expect("vm row");
    assert!(vmid >= 10_000);
    assert_eq!((power.as_str(), vcpu), ("running", 2));
    let o = get_json(&server, &format!("/api/operations/{op}"), Some(&token)).await;
    assert_eq!(o.json()["action"], "create");

    // PATCH with only desired_power stores it and queues an update.
    let path = format!("{base}/{rid}");
    let r = patch_json(
        &server,
        &path,
        json!({"spec": {"desired_power": "stopped"}}),
        Some(&token),
    )
    .await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
    let power: String =
        sqlx::query_scalar("select desired_power from virtual_machines where id = $1")
            .bind(rid)
            .fetch_one(server.pool())
            .await
            .expect("power");
    assert_eq!(power, "stopped");
    let g = get_json(&server, &path, Some(&token)).await;
    assert_eq!(g.json()["spec"]["desired_power"], "stopped");
    assert_eq!(g.json()["spec"]["vcpu"], 2);
    assert_eq!(g.json()["spec"]["cpu_type"], "x86-64-v3");
    assert_eq!(g.json()["generation"], 2);

    // A resize keeps the other fields.
    let r = patch_json(&server, &path, json!({"spec": {"vcpu": 4}}), Some(&token)).await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
    let g = get_json(&server, &path, Some(&token)).await;
    assert_eq!(g.json()["spec"]["vcpu"], 4);
    assert_eq!(g.json()["spec"]["desired_power"], "stopped");
}

#[tokio::test]
async fn real_vm_store_refuses_bad_specs() {
    let Some(server) = TestServer::start_real().await else {
        return;
    };
    let (_u, token) = signed_in(&server, "tae", false).await;
    let p = project(&server, &token).await;
    let world = seed_vm_world(server.pool(), p).await;
    let base = format!("/api/projects/{p}/vm");

    let mut body = vm_body(&world);
    body["spec"]["vcpu"] = json!(64);
    let r = post_json(&server, &base, body, Some(&token)).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.text);

    let mut body = vm_body(&world);
    body["spec"]["desired_power"] = json!("sideways");
    let r = post_json(&server, &base, body, Some(&token)).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.text);

    let mut body = vm_body(&world);
    body["spec"]["colour"] = json!("red");
    let r = post_json(&server, &base, body, Some(&token)).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.text);

    let mut body = vm_body(&world);
    body["spec"]["subnet_id"] = json!(Uuid::now_v7());
    let r = post_json(&server, &base, body, Some(&token)).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.text);

    let mut body = vm_body(&world);
    body["spec"].as_object_mut().expect("object").remove("vcpu");
    let r = post_json(&server, &base, body, Some(&token)).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.text);

    // Nothing was created.
    let (n,): (i64,) = sqlx::query_as("select count(*) from virtual_machines")
        .fetch_one(server.pool())
        .await
        .expect("count");
    assert_eq!(n, 0);

    // PATCH errors on an existing VM.
    let r = post_json(&server, &base, vm_body(&world), Some(&token)).await;
    let rid = uuid_of(&r.json(), "resource_id");
    let path = format!("{base}/{rid}");
    for spec in [
        json!({"desired_power": "sideways"}),
        json!({"vcpu": 0}),
        json!({"boot_disk_gib": 10}),
        json!({"subnet_id": Uuid::now_v7()}),
    ] {
        let r = patch_json(&server, &path, json!({ "spec": spec }), Some(&token)).await;
        assert_eq!(
            r.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{spec}: {}",
            r.text
        );
    }
    let g = get_json(&server, &path, Some(&token)).await;
    assert_eq!(g.json()["generation"], 1);
}

// ---- login keys, password and pinned host on the VM spec (KEY-01..04, VM-08) ----

const KEY_SAVED: &str =
    "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIDvqaOcw1cS5tOLE9yq0NsfKcJkuiOQuqKcB1IidWonF k1@nephos";
const KEY_PASTED: &str =
    "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAaekeIqEnVBZi8AeFsD5kLQFRUXdrgVw0YNm1XJ1yI+ k2@nephos";
const KEY_MEMBER: &str =
    "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAILwbXegY9phl36xsVT3/bXudfF9Fa3zf7f66+fq0RHor k3@nephos";

async fn add_member(pool: &PgPool, project: Uuid, user: Uuid, role: &str) {
    sqlx::query(
        "insert into project_members (project_id, user_id, role) values ($1, $2, $3::project_role)",
    )
    .bind(project)
    .bind(user)
    .bind(role)
    .execute(pool)
    .await
    .expect("add member");
}

/// Saves `key` on the profile of `user`, returning the key's id.
async fn save_key(pool: &PgPool, user: Uuid, name: &str, key: &str, fp: &str) -> Uuid {
    sqlx::query_scalar(
        "insert into ssh_keys (user_id, name, public_key, fingerprint) \
         values ($1, $2, $3, $4) returning id",
    )
    .bind(user)
    .bind(name)
    .bind(key)
    .bind(fp)
    .fetch_one(pool)
    .await
    .expect("save key")
}

#[tokio::test]
async fn vm_create_with_login_keys_and_password() {
    let Some(server) = TestServer::start_real().await else {
        return;
    };
    let (owner, token) = signed_in(&server, "tae", false).await;
    let (friend, _) = signed_in(&server, "friend", false).await;
    let p = project(&server, &token).await;
    add_member(server.pool(), p, friend.id, "member").await;
    let world = seed_vm_world(server.pool(), p).await;
    let saved = save_key(
        server.pool(),
        owner.id,
        "laptop",
        KEY_SAVED,
        "SHA256:7ZhLSINvkskRJ0QOpNvvvAv/hwX8+Cy+nkz3owif038",
    )
    .await;
    save_key(
        server.pool(),
        friend.id,
        "desk",
        KEY_MEMBER,
        "SHA256:3ZYTnWxgnnQ2AKtQHIyf+3jvdM0GjQ5vciVNRHoDXYc",
    )
    .await;
    let base = format!("/api/projects/{p}/vm");

    let mut body = vm_body(&world);
    body["spec"]["ssh_key_ids"] = json!([saved]);
    body["spec"]["ssh_public_keys"] = json!([KEY_PASTED, KEY_SAVED]);
    body["spec"]["member_key_user_ids"] = json!([friend.id]);
    body["spec"]["password_login"] = json!(true);
    body["spec"]["password"] = json!("s3cret-pass-phrase");
    let r = post_json(&server, &base, body, Some(&token)).await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
    let rid = uuid_of(&r.json(), "resource_id");

    // One row per key (the pasted copy of the saved key is deduplicated).
    let rows: Vec<(String, String)> = sqlx::query_as(
        "select source::text, public_key from vm_ssh_keys where vm_id = $1 order by source::text",
    )
    .bind(rid)
    .fetch_all(server.pool())
    .await
    .expect("keys");
    let sources: Vec<&str> = rows.iter().map(|(s, _)| s.as_str()).collect();
    assert_eq!(sources, ["member", "saved", "uploaded"], "{rows:?}");
    // Only the hash is stored; the password is not in the row or the answers.
    let hash: String =
        sqlx::query_scalar("select password_hash from virtual_machines where id = $1")
            .bind(rid)
            .fetch_one(server.pool())
            .await
            .expect("hash");
    assert!(hash.starts_with("$6$"), "{hash}");
    assert!(!hash.contains("s3cret"));
    let g = get_json(&server, &format!("{base}/{rid}"), Some(&token)).await;
    assert!(
        !g.text.contains("s3cret") && !g.text.contains("$6$"),
        "{}",
        g.text
    );
    assert_eq!(g.json()["spec"]["password_login"], true);
    assert!(g.json()["spec"].get("password").is_none());
}

#[tokio::test]
async fn vm_create_refuses_bad_login_fields() {
    let Some(server) = TestServer::start_real().await else {
        return;
    };
    let (_owner, token) = signed_in(&server, "tae", false).await;
    let (other, _) = signed_in(&server, "other", false).await;
    let p = project(&server, &token).await;
    let world = seed_vm_world(server.pool(), p).await;
    let theirs = save_key(
        server.pool(),
        other.id,
        "theirs",
        KEY_SAVED,
        "SHA256:theirs",
    )
    .await;
    let base = format!("/api/projects/{p}/vm");

    for (field, value) in [
        ("ssh_key_ids", json!([theirs])),
        ("ssh_key_ids", json!([Uuid::now_v7()])),
        ("ssh_public_keys", json!(["not a key"])),
        ("member_key_user_ids", json!([other.id])),
        ("password", json!("longenough")), // password_login is false
    ] {
        let mut body = vm_body(&world);
        body["spec"][field] = value.clone();
        let r = post_json(&server, &base, body, Some(&token)).await;
        assert_eq!(
            r.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{field}: {}",
            r.text
        );
    }
    let mut body = vm_body(&world);
    body["spec"]["password_login"] = json!(true);
    body["spec"]["password"] = json!("short");
    let r = post_json(&server, &base, body, Some(&token)).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.text);
    assert!(!r.text.contains("short\""), "{}", r.text);
    let (n,): (i64,) = sqlx::query_as("select count(*) from virtual_machines")
        .fetch_one(server.pool())
        .await
        .expect("count");
    assert_eq!(n, 0);

    // Login fields are create-only.
    let r = post_json(&server, &base, vm_body(&world), Some(&token)).await;
    let rid = uuid_of(&r.json(), "resource_id");
    let r = patch_json(
        &server,
        &format!("{base}/{rid}"),
        json!({"spec": {"password": "longenough-pw"}}),
        Some(&token),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.text);
}

/// A `resources` row without a subtype row (FK to the project holds; the
/// subtype tables have no FK checks that matter here).
async fn bare_resource(pool: &PgPool, project: Uuid, kind: &str, name: &str) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query("insert into resources (id, project_id, kind, name) values ($1, $2, $3, $4)")
        .bind(id)
        .bind(project)
        .bind(kind)
        .bind(name)
        .execute(pool)
        .await
        .expect("insert resource");
    id
}

#[tokio::test]
async fn real_net_store_creates_vpc_and_subnets() {
    let Some(server) = TestServer::start_net().await else {
        return;
    };
    let (_u, token) = signed_in(&server, "tae", false).await;
    let p = project(&server, &token).await;
    let vpc_base = format!("/api/projects/{p}/vpc");
    let sub_base = format!("/api/projects/{p}/subnet");

    // The kinds list marks vpc and subnet writable now that they have stores.
    let r = get_json(&server, "/api/kinds", Some(&token)).await;
    let kinds_json = r.json();
    let kinds = kinds_json.as_array().expect("array");
    assert_eq!(
        kinds
            .iter()
            .find(|k| k["kind"] == "vpc")
            .expect("vpc")
            .get("writable"),
        Some(&json!(true))
    );
    assert_eq!(
        kinds
            .iter()
            .find(|k| k["kind"] == "subnet")
            .expect("subnet")
            .get("writable"),
        Some(&json!(true))
    );

    // A VPC has no spec fields; the empty spec allocates the VRF VNI and the
    // SDN zone into the vpcs row inside the create transaction (#188, A).
    let r = post_json(
        &server,
        &vpc_base,
        json!({"name": "net", "spec": {}}),
        Some(&token),
    )
    .await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
    let vpc_id = uuid_of(&r.json(), "resource_id");
    let (vni, zone): (i32, String) =
        sqlx::query_as("select vrf_vni, sdn_zone from vpcs where id = $1")
            .bind(vpc_id)
            .fetch_one(server.pool())
            .await
            .expect("vpcs row");
    assert!(
        (1000..=16_777_215).contains(&vni),
        "VRF VNI from the IPAM window"
    );
    assert!(zone.starts_with("nx") && zone.len() == 8, "{zone}");
    // One reconcile job is queued with the create.
    let (jobs,): (i64,) = sqlx::query_as("select count(*) from jobs where resource_id = $1")
        .bind(vpc_id)
        .fetch_one(server.pool())
        .await
        .expect("jobs");
    assert_eq!(jobs, 1);
    // The spec reads back empty: the row is the spec.
    let g = get_json(&server, &format!("{vpc_base}/{vpc_id}"), Some(&token)).await;
    assert_eq!(g.status, StatusCode::OK, "{}", g.text);
    assert_eq!(g.json()["spec"], json!({}));
    assert_eq!(g.json()["phase"], "pending");

    // A subnet without a cidr: the first free /24 after the reserved four,
    // the VNI derived from the third octet, a derived VNet id, SNAT on.
    let r = post_json(
        &server,
        &sub_base,
        json!({"name": "sub-a", "parent_id": vpc_id, "spec": {}}),
        Some(&token),
    )
    .await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
    let sub_a = uuid_of(&r.json(), "resource_id");
    let (cidr, vni, vnet, ia): (String, i32, String, bool) = sqlx::query_as(
        "select cidr::text, vni, vnet_id, internet_access from subnets where id = $1",
    )
    .bind(sub_a)
    .fetch_one(server.pool())
    .await
    .expect("subnets row");
    assert_eq!(cidr, "172.16.4.0/24", "the first free /24");
    assert_eq!(vni, 4, "the VNI is the third octet");
    assert!(vnet.starts_with("nx") && vnet.len() == 8, "{vnet}");
    assert!(ia, "SNAT is on by default");
    // The spec reads back the stored allocation.
    let g = get_json(&server, &format!("{sub_base}/{sub_a}"), Some(&token)).await;
    assert_eq!(
        g.json()["spec"],
        json!({"cidr": "172.16.4.0/24", "vni": 4, "snat": true})
    );
    assert_eq!(g.json()["parent_id"], vpc_id.to_string());

    // A chosen /24, VNI and SNAT switch are honored.
    let r = post_json(
        &server,
        &sub_base,
        json!({"name": "sub-b", "parent_id": vpc_id,
               "spec": {"cidr": "172.16.10.0/24", "vni": 777, "snat": false}}),
        Some(&token),
    )
    .await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
    let sub_b = uuid_of(&r.json(), "resource_id");
    let (cidr, vni, ia): (String, i32, bool) =
        sqlx::query_as("select cidr::text, vni, internet_access from subnets where id = $1")
            .bind(sub_b)
            .fetch_one(server.pool())
            .await
            .expect("sub-b row");
    assert_eq!(cidr, "172.16.10.0/24");
    assert_eq!(vni, 777, "the chosen VNI is kept");
    assert!(!ia, "the SNAT switch is stored");

    // The next automatic allocation skips the reserved and the taken blocks.
    let r = post_json(
        &server,
        &sub_base,
        json!({"name": "sub-c", "parent_id": vpc_id, "spec": {}}),
        Some(&token),
    )
    .await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
    let sub_c = uuid_of(&r.json(), "resource_id");
    let (cidr, vni): (String, i32) =
        sqlx::query_as("select cidr::text, vni from subnets where id = $1")
            .bind(sub_c)
            .fetch_one(server.pool())
            .await
            .expect("sub-c row");
    assert_eq!(cidr, "172.16.5.0/24", "the next free /24");
    assert_eq!(vni, 5);
}

#[tokio::test]
async fn real_net_store_changes_snat_and_renames() {
    let Some(server) = TestServer::start_net().await else {
        return;
    };
    let (_u, token) = signed_in(&server, "tae", false).await;
    let p = project(&server, &token).await;
    let vpc_base = format!("/api/projects/{p}/vpc");
    let sub_base = format!("/api/projects/{p}/subnet");

    let r = post_json(
        &server,
        &vpc_base,
        json!({"name": "net", "spec": {}}),
        Some(&token),
    )
    .await;
    let vpc_id = uuid_of(&r.json(), "resource_id");
    let r = post_json(
        &server,
        &sub_base,
        json!({"name": "sub-a", "parent_id": vpc_id, "spec": {}}),
        Some(&token),
    )
    .await;
    let sub_a = uuid_of(&r.json(), "resource_id");
    let path = format!("{sub_base}/{sub_a}");

    // Only `snat` can change after the create: a spec edit answers 202,
    // bumps the generation, and the subnets column follows.
    let r = patch_json(
        &server,
        &path,
        json!({"spec": {"snat": false}}),
        Some(&token),
    )
    .await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
    let ia: bool = sqlx::query_scalar("select internet_access from subnets where id = $1")
        .bind(sub_a)
        .fetch_one(server.pool())
        .await
        .expect("internet_access");
    assert!(!ia, "the column follows the switch");
    let op = uuid_of(&r.json(), "operation_id");
    let o = get_json(&server, &format!("/api/operations/{op}"), Some(&token)).await;
    assert_eq!(o.json()["action"], "update");
    assert_eq!(o.json()["target_generation"], 2);
    // And back on, keeping the stored allocation intact.
    let r = patch_json(
        &server,
        &path,
        json!({"spec": {"snat": true}}),
        Some(&token),
    )
    .await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
    let (ia, cidr, vni): (bool, String, i32) =
        sqlx::query_as("select internet_access, cidr::text, vni from subnets where id = $1")
            .bind(sub_a)
            .fetch_one(server.pool())
            .await
            .expect("row");
    assert!(ia);
    assert_eq!(
        (cidr.as_str(), vni),
        ("172.16.4.0/24", 4),
        "the allocation is untouched"
    );
    let g = get_json(&server, &path, Some(&token)).await;
    assert_eq!(g.json()["generation"], 3);
    assert_eq!(
        g.json()["spec"],
        json!({"cidr": "172.16.4.0/24", "vni": 4, "snat": true})
    );

    // Renames answer 200, never queue an operation, and never bump the
    // generation, so Proxmox is not touched (PRJ-05) — for subnets and VPCs.
    let r = patch_json(&server, &path, json!({"name": "sub-a2"}), Some(&token)).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert!(r.json()["operation_id"].is_null());
    let g = get_json(&server, &path, Some(&token)).await;
    assert_eq!(g.json()["name"], "sub-a2");
    assert_eq!(g.json()["generation"], 3);
    let r = patch_json(
        &server,
        &format!("{vpc_base}/{vpc_id}"),
        json!({"name": "net2"}),
        Some(&token),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert!(r.json()["operation_id"].is_null());
}

#[tokio::test]
async fn real_net_store_refuses_bad_net_specs() {
    let Some(server) = TestServer::start_net().await else {
        return;
    };
    let (_u, token) = signed_in(&server, "tae", false).await;
    let p = project(&server, &token).await;
    let vpc_base = format!("/api/projects/{p}/vpc");
    let sub_base = format!("/api/projects/{p}/subnet");

    // A VPC spec has no fields; anything but the empty object is refused,
    // and a missing spec is 400.
    for (body, why) in [
        (json!({"name": "vpc-x", "spec": {"vni": 1}}), "a spec field"),
        (
            json!({"name": "vpc-x", "spec": "nope"}),
            "a non-object spec",
        ),
        (json!({"name": "vpc-x", "spec": [1]}), "an array spec"),
        (json!({"name": "vpc-y"}), "a missing spec"),
    ] {
        let expected = if body.get("spec").is_none() {
            StatusCode::BAD_REQUEST
        } else {
            StatusCode::UNPROCESSABLE_ENTITY
        };
        let r = post_json(&server, &vpc_base, body, Some(&token)).await;
        assert_eq!(r.status, expected, "{why}: {}", r.text);
    }
    let r = post_json(
        &server,
        &vpc_base,
        json!({"name": "net", "spec": {}}),
        Some(&token),
    )
    .await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
    let vpc_id = uuid_of(&r.json(), "resource_id");
    let vpc_vni: i32 = sqlx::query_scalar("select vrf_vni from vpcs where id = $1")
        .bind(vpc_id)
        .fetch_one(server.pool())
        .await
        .expect("vpc vni");

    // A subnet needs a live VPC parent in the same project.
    let r = post_json(
        &server,
        &sub_base,
        json!({"name": "sub-x", "spec": {}}),
        Some(&token),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.text);
    let vm = bare_resource(server.pool(), p, "vm", "vm-x").await;
    let r = post_json(
        &server,
        &sub_base,
        json!({"name": "sub-x", "parent_id": vm, "spec": {}}),
        Some(&token),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.text);
    // A VPC whose vpcs row is not committed yet refuses subnets.
    let bare_vpc = bare_resource(server.pool(), p, "vpc", "vpc-bare").await;
    let r = post_json(
        &server,
        &sub_base,
        json!({"name": "sub-x", "parent_id": bare_vpc, "spec": {}}),
        Some(&token),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.text);

    // The first subnet claims 172.16.10.0/24 (VNI 10 by derivation).
    let r = post_json(
        &server,
        &sub_base,
        json!({"name": "sub-a", "parent_id": vpc_id,
               "spec": {"cidr": "172.16.10.0/24"}}),
        Some(&token),
    )
    .await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
    let sub_a = uuid_of(&r.json(), "resource_id");
    let path = format!("{sub_base}/{sub_a}");

    async fn refused(server: &TestServer, token: &str, sub_base: &str, body: Value, why: &str) {
        let r = post_json(server, sub_base, body, Some(token)).await;
        assert_eq!(
            r.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{why}: {}",
            r.text
        );
    }
    // Bad /24s (NET-02, NET-09, NET-10).
    refused(
        &server,
        &token,
        &sub_base,
        json!({"name": "s1", "parent_id": vpc_id, "spec": {"cidr": "172.16.2.0/24"}}),
        "reserved octet",
    )
    .await;
    refused(
        &server,
        &token,
        &sub_base,
        json!({"name": "s2", "parent_id": vpc_id, "spec": {"cidr": "10.0.0.0/24"}}),
        "outside the range",
    )
    .await;
    refused(
        &server,
        &token,
        &sub_base,
        json!({"name": "s3", "parent_id": vpc_id, "spec": {"cidr": "172.16.10.0/16"}}),
        "not a /24",
    )
    .await;
    refused(
        &server,
        &token,
        &sub_base,
        json!({"name": "s4", "parent_id": vpc_id, "spec": {"cidr": "172.16.10.5/24"}}),
        "host bits",
    )
    .await;
    refused(
        &server,
        &token,
        &sub_base,
        json!({"name": "s5", "parent_id": vpc_id, "spec": {"cidr": 5}}),
        "not a string",
    )
    .await;
    refused(
        &server,
        &token,
        &sub_base,
        json!({"name": "s6", "parent_id": vpc_id, "spec": {"cidr": "172.16.10.0/24"}}),
        "already allocated",
    )
    .await;
    // Bad VNIs (NET-06): out of bounds, held by the VPC's VRF, held by a subnet,
    // not a number.
    for (vni, why) in [
        (json!(0), "zero"),
        (json!(-1), "negative"),
        (json!(20_000_000), "above 2^24"),
        (json!(vpc_vni), "held by the VPC"),
        (json!(10), "held by a subnet"),
        (json!("7"), "not a number"),
    ] {
        refused(
            &server,
            &token,
            &sub_base,
            json!({"name": "vn", "parent_id": vpc_id, "spec": {"vni": vni}}),
            why,
        )
        .await;
    }
    // Unknown fields and a non-boolean SNAT.
    refused(
        &server,
        &token,
        &sub_base,
        json!({"name": "s7", "parent_id": vpc_id, "spec": {"bogus": 1}}),
        "unknown field",
    )
    .await;
    refused(
        &server,
        &token,
        &sub_base,
        json!({"name": "s8", "parent_id": vpc_id, "spec": {"snat": "yes"}}),
        "snat not a boolean",
    )
    .await;
    refused(
        &server,
        &token,
        &sub_base,
        json!({"name": "s9", "parent_id": vpc_id, "spec": "nope"}),
        "spec not an object",
    )
    .await;
    // Nothing but sub-a was created.
    let n: i64 = sqlx::query_scalar("select count(*) from subnets")
        .fetch_one(server.pool())
        .await
        .expect("count");
    assert_eq!(n, 1);

    // PATCH: `cidr` and `vni` are immutable, a bad `snat` is refused, and a
    // VPC spec edit is refused (its spec has no fields).
    for (spec, why) in [
        (json!({"cidr": "172.16.11.0/24"}), "cidr immutable"),
        (json!({"vni": 77}), "vni immutable"),
        (json!({"snat": "yes"}), "bad snat"),
    ] {
        let r = patch_json(&server, &path, json!({"spec": spec}), Some(&token)).await;
        assert_eq!(
            r.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{why}: {}",
            r.text
        );
    }
    let r = patch_json(
        &server,
        &format!("{vpc_base}/{vpc_id}"),
        json!({"spec": {"vni": 5}}),
        Some(&token),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.text);
    // The generation was not bumped by any of the refused edits.
    let g = get_json(&server, &path, Some(&token)).await;
    assert_eq!(g.json()["generation"], 1);
}

#[tokio::test]
async fn pinned_host_is_admin_only() {
    let Some(server) = TestServer::start_real().await else {
        return;
    };
    let (_owner, token) = signed_in(&server, "tae", false).await;
    let (_admin, admin_token) = signed_in(&server, "root", true).await;
    let p = project(&server, &token).await;
    let world = seed_vm_world(server.pool(), p).await;
    let host: Uuid = sqlx::query_scalar(
        "insert into hosts (name, pve_node, cpu_threads, memory_mib) \
         values ('node-1', 'node-1', 16, 32768) returning id",
    )
    .fetch_one(server.pool())
    .await
    .expect("host");
    let base = format!("/api/projects/{p}/vm");
    let mut body = vm_body(&world);
    body["spec"]["pinned_host_id"] = json!(host);

    let r = post_json(&server, &base, body.clone(), Some(&token)).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.text);
    let r = post_json(&server, &base, body, Some(&admin_token)).await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
}

// ---- lists for the Create VM form ----

#[tokio::test]
async fn create_form_lists_and_their_access() {
    let Some(server) = TestServer::start_real().await else {
        return;
    };
    let (_owner, token) = signed_in(&server, "tae", false).await;
    let (_stranger, stranger) = signed_in(&server, "stranger", false).await;
    let (_admin, admin) = signed_in(&server, "root", true).await;
    let p = project(&server, &token).await;
    let world = seed_vm_world(server.pool(), p).await;
    sqlx::query("update storage_classes set is_default = true where id = $1")
        .bind(world.class)
        .execute(server.pool())
        .await
        .expect("default class");
    sqlx::query(
        "insert into hosts (name, pve_node, cpu_threads, memory_mib) \
         values ('node-1', 'node-1', 16, 32768)",
    )
    .execute(server.pool())
    .await
    .expect("host");

    // Anonymous callers get 401 everywhere.
    for path in ["/api/shapes", "/api/storage-classes", "/api/hosts"] {
        let r = get_json(&server, path, None).await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{path}");
    }
    let r = get_json(&server, &format!("/api/projects/{p}/subnets"), None).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);

    // Shapes: any signed-in member reads them.
    let r = get_json(&server, "/api/shapes", Some(&token)).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert!(!r.json().as_array().expect("series").is_empty());

    // Storage classes with the default marked.
    let r = get_json(&server, "/api/storage-classes", Some(&token)).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.json()[0]["name"], "flex");
    assert_eq!(r.json()[0]["is_default"], true);

    // Hosts: administrators only.
    let r = get_json(&server, "/api/hosts", Some(&token)).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.text);
    let r = get_json(&server, "/api/hosts", Some(&admin)).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.json()[0]["name"], "node-1");
    assert_eq!(r.json()[0]["maintenance"], false);

    // Subnets: members read them, non-members get 404.
    let r = get_json(&server, &format!("/api/projects/{p}/subnets"), Some(&token)).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.json()[0]["id"], json!(world.subnet));
    assert_eq!(r.json()[0]["cidr"], "172.16.5.0/24");
    assert_eq!(r.json()[0]["vpc_name"], "net");
    let r = get_json(
        &server,
        &format!("/api/projects/{p}/subnets"),
        Some(&stranger),
    )
    .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "{}", r.text);
}

#[tokio::test]
async fn vm_create_never_places_a_key_with_a_newline() {
    let Some(server) = TestServer::start_real().await else {
        return;
    };
    let (owner, token) = signed_in(&server, "tae", false).await;
    let (friend, _) = signed_in(&server, "friend", false).await;
    let p = project(&server, &token).await;
    add_member(server.pool(), p, friend.id, "member").await;
    let world = seed_vm_world(server.pool(), p).await;
    let evil = format!("{KEY_SAVED}\nssh-rsa AAAAB3NzaC1yc2EAAAADAQABAAAAgQC evil@x");
    let saved = save_key(server.pool(), owner.id, "bad", &evil, "SHA256:bad1").await;
    save_key(server.pool(), friend.id, "bad", &evil, "SHA256:bad2").await;
    let base = format!("/api/projects/{p}/vm");

    // A pasted key whose comment holds a newline is cleaned or refused.
    let mut body = vm_body(&world);
    body["spec"]["ssh_public_keys"] = json!([format!("{KEY_PASTED}\nssh-rsa AAAAB3 evil")]);
    body["spec"]["member_key_user_ids"] = json!([friend.id]);
    let r = post_json(&server, &base, body, Some(&token)).await;
    assert!(
        r.status == StatusCode::ACCEPTED || r.status == StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        r.text
    );
    // A saved key with a newline in its stored text is cleaned or refused.
    let mut body = vm_body(&world);
    body["name"] = json!("web2");
    body["spec"]["ssh_key_ids"] = json!([saved]);
    let r = post_json(&server, &base, body, Some(&token)).await;
    assert!(
        r.status == StatusCode::ACCEPTED || r.status == StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        r.text
    );
    let bad: i64 = sqlx::query_scalar(
        "select count(*) from vm_ssh_keys where public_key ~ '[[:cntrl:]]' or public_key like '%evil%'",
    )
    .fetch_one(server.pool())
    .await
    .expect("count");
    assert_eq!(bad, 0, "no stored key line holds a control character");
}

#[tokio::test]
async fn pinned_host_refusal_does_not_reveal_whether_the_host_exists() {
    let Some(server) = TestServer::start_real().await else {
        return;
    };
    let (_owner, token) = signed_in(&server, "tae", false).await;
    let p = project(&server, &token).await;
    let world = seed_vm_world(server.pool(), p).await;
    let mut body = vm_body(&world);
    body["spec"]["pinned_host_id"] = json!(Uuid::now_v7());
    let r = post_json(
        &server,
        &format!("/api/projects/{p}/vm"),
        body,
        Some(&token),
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.text);
}
