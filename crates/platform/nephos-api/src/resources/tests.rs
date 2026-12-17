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
use std::sync::Arc;
use tower::ServiceExt as _;
use uuid::Uuid;

use async_trait::async_trait;
use sqlx::{PgConnection, PgPool};

use super::{KindSpecStore, KindSpecs, SpecError, VmSpecStore, VolumeSpecStore};
use crate::AppState;
use crate::auth::{LOGIN_PATH, hash};
mod operation_steps;
mod secgroup;
mod spec_written;
mod subnet;
mod vm;
mod vpc;
mod vpc_firewall;

/// A running API router with its own fresh, migrated database.
pub(super) struct TestServer {
    app: Router,
    state: AppState,
    _database: TestDatabase,
}

impl TestServer {
    pub(super) async fn start() -> Option<Self> {
        Self::start_with(|_| Arc::new(FakeVm)).await
    }

    /// A server whose `vm` store is the real [`VmSpecStore`].
    async fn start_real() -> Option<Self> {
        Self::start_with(|pool| Arc::new(VmSpecStore::new(pool.clone()))).await
    }

    async fn start_with(vm: impl FnOnce(&PgPool) -> Arc<dyn KindSpecStore>) -> Option<Self> {
        Self::start_with_specs(|pool| KindSpecs::new().with(vm(pool))).await
    }

    async fn start_with_specs(specs: impl FnOnce(&PgPool) -> KindSpecs) -> Option<Self> {
        Self::start_with_state(move |state| {
            let kind_specs = specs(state.db().pool());
            state.with_kind_specs(kind_specs)
        })
        .await
    }

    /// A server over a prepared state (tests install extra fakes).
    async fn start_with_state(prepare: impl FnOnce(AppState) -> AppState) -> Option<Self> {
        let database = TestDatabase::new().await.ok()?;
        let db = Database::connect(database.url()).await.ok()?;
        let state = prepare(AppState::new(db));
        let app = crate::router(state.clone());
        Some(Self {
            app,
            state,
            _database: database,
        })
    }

    pub(super) fn pool(&self) -> &sqlx::PgPool {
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

pub(super) struct TestResponse {
    pub(super) status: StatusCode,
    pub(super) headers: HeaderMap,
    pub(super) text: String,
}

impl TestResponse {
    pub(super) fn json(&self) -> Value {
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

pub(super) async fn post_json(
    server: &TestServer,
    path: &str,
    body: Value,
    token: Option<&str>,
) -> TestResponse {
    server
        .send(request(Method::POST, path, Some(&body), token))
        .await
}

pub(super) async fn get_json(server: &TestServer, path: &str, token: Option<&str>) -> TestResponse {
    server.send(request(Method::GET, path, None, token)).await
}

pub(super) async fn patch_json(
    server: &TestServer,
    path: &str,
    body: Value,
    token: Option<&str>,
) -> TestResponse {
    server
        .send(request(Method::PATCH, path, Some(&body), token))
        .await
}

pub(super) async fn put_json(
    server: &TestServer,
    path: &str,
    body: Value,
    token: Option<&str>,
) -> TestResponse {
    server
        .send(request(Method::PUT, path, Some(&body), token))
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
pub(super) async fn signed_in(
    server: &TestServer,
    username: &str,
    is_admin: bool,
) -> (users::User, String) {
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

pub(super) async fn project(server: &TestServer, token: &str) -> Uuid {
    let r = post_json(
        server,
        "/api/projects",
        json!({ "name": "alpha" }),
        Some(token),
    )
    .await;
    r.json()["id"].as_str().expect("id").parse().expect("uuid")
}

pub(super) fn uuid_of(v: &Value, key: &str) -> Uuid {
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

async fn seed_volume_storage(pool: &PgPool) -> Uuid {
    let class: Uuid = sqlx::query_scalar(
        "insert into storage_classes (name, is_default) values ('fast', true) returning id",
    )
    .fetch_one(pool)
    .await
    .expect("storage class");
    sqlx::query(
        "with host as (
            insert into hosts (name, pve_node, cpu_threads, memory_mib)
            values ('node-1', 'node-1', 8, 8192) returning id
         )
         insert into host_storages (host_id, pve_storage, storage_class_id, total_bytes, used_bytes, observed_at)
         select id, 'local-lvm', $1, 100::bigint << 30, 70::bigint << 30, now() from host",
    )
    .bind(class)
    .execute(pool)
    .await
    .expect("storage inventory");
    class
}

#[tokio::test]
async fn volume_create_at_capacity_limit_returns_an_independent_volume() {
    let Some(server) = TestServer::start_with(|_| Arc::new(VolumeSpecStore)).await else {
        return;
    };
    let class = seed_volume_storage(server.pool()).await;
    let (_, token) = signed_in(&server, "tae", false).await;
    let project = project(&server, &token).await;
    let path = format!("/api/projects/{project}/volume");
    let response = post_json(
        &server,
        &path,
        json!({"spec": {"size_gib": 10}}),
        Some(&token),
    )
    .await;
    assert_eq!(response.status, StatusCode::ACCEPTED, "{}", response.text);
    let id = uuid_of(&response.json(), "resource_id");
    let operation = uuid_of(&response.json(), "operation_id");
    let detail = format!("{path}/{id}");
    let response = get_json(&server, &detail, Some(&token)).await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text);
    assert_eq!(
        response.json()["spec"],
        json!({"size_gib": 10, "storage_class_id": class, "vm_id": null})
    );
    assert_eq!(response.json()["current_operation_id"], json!(operation));
    let (serial, independent): (String, bool) = sqlx::query_as(
        "select serial, storage_id is null and vm_id is null and scsi_slot is null
             and not delete_with_vm from volumes where id = $1",
    )
    .bind(id)
    .fetch_one(server.pool())
    .await
    .expect("volume row");
    assert_eq!(serial, format!("nephos-vol-{id}"));
    assert!(independent);

    let patch = patch_json(
        &server,
        &detail,
        json!({"spec": {"size_gib": 9}}),
        Some(&token),
    )
    .await;
    assert_eq!(patch.status, StatusCode::CONFLICT, "{}", patch.text);
    let response = get_json(&server, &detail, Some(&token)).await;
    assert_eq!(response.json()["spec"]["size_gib"], 10);
    assert_eq!(response.json()["generation"], 1);

    let explicit = post_json(
        &server,
        &path,
        json!({"spec": {"size_gib": 1, "storage_class_id": class}}),
        Some(&token),
    )
    .await;
    assert_eq!(explicit.status, StatusCode::ACCEPTED, "{}", explicit.text);
}

#[tokio::test]
async fn volume_create_refuses_invalid_specs_and_unusable_storage() {
    let Some(server) = TestServer::start_with(|_| Arc::new(VolumeSpecStore)).await else {
        return;
    };
    let (_, token) = signed_in(&server, "tae", false).await;
    let project = project(&server, &token).await;
    let path = format!("/api/projects/{project}/volume");
    let missing = post_json(
        &server,
        &path,
        json!({"spec": {"size_gib": 1}}),
        Some(&token),
    )
    .await;
    assert_eq!(
        missing.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        missing.text
    );
    assert!(missing.text.contains("no default storage class"));

    seed_volume_storage(server.pool()).await;
    let parent = vpc::bare_resource(server.pool(), project, "vm", "guest").await;
    for body in [
        json!({"spec": {"size_gib": 0}}),
        json!({"spec": {"size_gib": -1}}),
        json!({"spec": {"size_gib": 1.5}}),
        json!({"spec": {"size_gib": 2147483648_i64}}),
        json!({"spec": {"size_gib": 1, "storage_class_id": Uuid::now_v7()}}),
        json!({"spec": {"size_gib": 1, "vm_id": parent}}),
        json!({"spec": {"size_gib": 11}}),
        json!({"spec": {"size_gib": 1}, "parent_id": parent}),
    ] {
        let response = post_json(&server, &path, body.clone(), Some(&token)).await;
        assert_eq!(
            response.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{body}: {}",
            response.text
        );
    }

    for query in [
        "update hosts set maintenance = true",
        "update hosts set maintenance = false; update host_storages set used_bytes = null",
        "update host_storages set used_bytes = 0, total_bytes = 0",
    ] {
        sqlx::raw_sql(query)
            .execute(server.pool())
            .await
            .expect("inventory change");
        let response = post_json(
            &server,
            &path,
            json!({"spec": {"size_gib": 1}}),
            Some(&token),
        )
        .await;
        assert_eq!(
            response.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{query}: {}",
            response.text
        );
        assert!(response.text.contains("enough free space"));
    }
    let response = get_json(&server, &path, Some(&token)).await;
    assert_eq!(response.status, StatusCode::OK);
    assert_eq!(response.json(), json!([]), "refusals must leave no volumes");
}
