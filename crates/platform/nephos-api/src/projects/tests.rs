//! End-to-end tests of the project routes through the real router and a real
//! database.
//!
//! Each test starts its own server over a fresh database and returns early
//! when no test PostgreSQL is reachable (the harness prints why).

use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use nephos_store::users::{self, NewUser};
use nephos_store::{Database, TestDatabase};
use serde_json::{Value, json};
use sqlx;
use tower::ServiceExt as _;
use uuid::Uuid;

use crate::AppState;
use crate::auth::{LOGIN_PATH, hash};
use crate::resources::{KindSpecs, VpcSpecStore};

mod delete_race;

/// A running API router with its own fresh, migrated database.
struct TestServer {
    app: Router,
    state: AppState,
    _database: TestDatabase,
}

impl TestServer {
    async fn start() -> Option<Self> {
        let database = TestDatabase::new().await.ok()?;
        let db = Database::connect(database.url()).await.ok()?;
        let vpc_store = VpcSpecStore::new(db.pool().clone());
        let state = AppState::new(db)
            .with_kind_specs(KindSpecs::new().with(std::sync::Arc::new(vpc_store)));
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

async fn create_project(server: &TestServer, token: &str) -> Uuid {
    let created = post_json(
        server,
        "/api/projects",
        json!({ "name": "doomed" }),
        Some(token),
    )
    .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text);
    created.json()["id"]
        .as_str()
        .expect("an id")
        .parse()
        .expect("a uuid")
}

async fn deleting_project(server: &TestServer, token: &str) -> String {
    let id = create_project(server, token).await;
    let path = format!("/api/projects/{id}");
    let deleted = delete_json(server, &path, Some(token)).await;
    assert_eq!(deleted.status, StatusCode::ACCEPTED, "{}", deleted.text);
    path
}

#[tokio::test]
async fn create_and_list_projects() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (_user, token) = signed_in(&server, "tae", false).await;

    // An empty name is generated (Oracle-style).
    let response = post_json(
        &server,
        "/api/projects",
        json!({ "name": "" }),
        Some(&token),
    )
    .await;
    assert_eq!(response.status, StatusCode::CREATED, "{}", response.text);
    let project = response.json();
    let name = project["name"].as_str().expect("a name").to_owned();
    assert!(!name.is_empty());
    let id: Uuid = project["id"]
        .as_str()
        .expect("an id")
        .parse()
        .expect("a uuid");

    // Listing shows it.
    let list = get_json(&server, "/api/projects", Some(&token)).await;
    assert_eq!(list.status, StatusCode::OK, "{}", list.text);
    let names: Vec<Value> = list.json().as_array().expect("an array").to_vec();
    assert!(
        names.iter().any(|p| p["id"] == id.to_string()),
        "created project listed: {}",
        list.text
    );

    // Getting it works.
    let get = get_json(&server, &format!("/api/projects/{id}"), Some(&token)).await;
    assert_eq!(get.status, StatusCode::OK, "{}", get.text);
    assert_eq!(get.json()["name"], name);
}

#[tokio::test]
async fn rename_and_soft_delete() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (_user, token) = signed_in(&server, "tae", false).await;

    let response = post_json(
        &server,
        "/api/projects",
        json!({ "name": "alpha" }),
        Some(&token),
    )
    .await;
    assert_eq!(response.status, StatusCode::CREATED, "{}", response.text);
    let id: Uuid = response.json()["id"]
        .as_str()
        .expect("an id")
        .parse()
        .expect("a uuid");

    // Rename.
    let renamed = patch_json(
        &server,
        &format!("/api/projects/{id}"),
        json!({ "name": "beta" }),
        Some(&token),
    )
    .await;
    assert_eq!(renamed.status, StatusCode::OK, "{}", renamed.text);
    assert_eq!(renamed.json()["name"], "beta");

    // Illegal name refused.
    let bad = patch_json(
        &server,
        &format!("/api/projects/{id}"),
        json!({ "name": "Bad" }),
        Some(&token),
    )
    .await;
    assert_eq!(bad.status, StatusCode::BAD_REQUEST, "{}", bad.text);

    // Delete marks deleting_at and hides it.
    let deleted = delete_json(&server, &format!("/api/projects/{id}"), Some(&token)).await;
    assert_eq!(deleted.status, StatusCode::ACCEPTED, "{}", deleted.text);
    let gone = get_json(&server, &format!("/api/projects/{id}"), Some(&token)).await;
    assert_eq!(gone.status, StatusCode::NOT_FOUND, "{}", gone.text);

    // A missing project is not found.
    let missing = delete_json(
        &server,
        &format!("/api/projects/{}", Uuid::now_v7()),
        Some(&token),
    )
    .await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND, "{}", missing.text);
}

#[tokio::test]
async fn members_add_change_remove() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (owner, token) = signed_in(&server, "owner", false).await;
    let (member, _) = signed_in(&server, "member", false).await;
    let (_viewer, _) = signed_in(&server, "viewer", false).await;

    let response = post_json(
        &server,
        "/api/projects",
        json!({ "name": "demo" }),
        Some(&token),
    )
    .await;
    assert_eq!(response.status, StatusCode::CREATED, "{}", response.text);
    let id: Uuid = response.json()["id"]
        .as_str()
        .expect("an id")
        .parse()
        .expect("a uuid");

    // Owner adds a member.
    let added = post_json(
        &server,
        &format!("/api/projects/{id}/members/{}", member.id),
        json!({ "role": "member" }),
        Some(&token),
    )
    .await;
    assert_eq!(added.status, StatusCode::CREATED, "{}", added.text);
    assert_eq!(added.json()["role"], "member");

    // Non-owner cannot add a member (viewer).
    let (viewer_user, viewer_token) = signed_in(&server, "viewer2", false).await;
    // make viewer2 a member first
    sqlx::query("insert into project_members (project_id, user_id, role, added_by) values ($1, $2, 'viewer'::project_role, $3)")
        .bind(id)
        .bind(viewer_user.id)
        .bind(owner.id)
        .execute(server.pool())
        .await
        .expect("add viewer member");
    // A target user that exists but is not a member of the project.
    let (target, _) = signed_in(&server, "target", false).await;
    let refused = post_json(
        &server,
        &format!("/api/projects/{id}/members/{}", target.id),
        json!({ "role": "member" }),
        Some(&viewer_token),
    )
    .await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN, "{}", refused.text);

    // Change role to viewer.
    let changed = patch_json(
        &server,
        &format!("/api/projects/{id}/members/{}", member.id),
        json!({ "role": "viewer" }),
        Some(&token),
    )
    .await;
    assert_eq!(changed.status, StatusCode::OK, "{}", changed.text);
    assert_eq!(changed.json()["role"], "viewer");

    // Remove.
    let removed = delete_json(
        &server,
        &format!("/api/projects/{id}/members/{}", member.id),
        Some(&token),
    )
    .await;
    assert_eq!(removed.status, StatusCode::NO_CONTENT, "{}", removed.text);
}

#[tokio::test]
async fn non_member_receives_404() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (_user, token) = signed_in(&server, "nobody", false).await;

    let id = Uuid::now_v7();
    let get = get_json(&server, &format!("/api/projects/{id}"), Some(&token)).await;
    assert_eq!(get.status, StatusCode::NOT_FOUND, "{}", get.text);
}

#[tokio::test]
async fn unauthenticated_is_401() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let post = post_json(&server, "/api/projects", json!({ "name": "x" }), None).await;
    assert_eq!(post.status, StatusCode::UNAUTHORIZED, "{}", post.text);
    let get = get_json(&server, "/api/projects", None).await;
    assert_eq!(get.status, StatusCode::UNAUTHORIZED, "{}", get.text);
}

#[tokio::test]
async fn write_in_deleting_project_is_409() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (_, token) = signed_in(&server, "owner", false).await;
    let path = deleting_project(&server, &token).await;
    let target = create_user(&server.state, "target", false).await;
    let resource = post_json(
        &server,
        &format!("{path}/vpc"),
        json!({ "name": "extra-vpc", "spec": {} }),
        Some(&token),
    )
    .await;
    let membership = post_json(
        &server,
        &format!("{path}/members/{}", target.id),
        json!({ "role": "member" }),
        Some(&token),
    )
    .await;
    for response in [resource, membership] {
        assert_eq!(response.status, StatusCode::CONFLICT, "{}", response.text);
        assert_eq!(response.json()["error"], "the project is being deleted");
    }
}

#[tokio::test]
async fn resource_write_waits_for_project_state_and_rejects_deletion() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (_, token) = signed_in(&server, "owner", false).await;
    let project = create_project(&server, &token).await;
    let mut teardown = server.pool().begin().await.expect("teardown transaction");
    let teardown_pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *teardown)
        .await
        .expect("teardown connection");
    sqlx::query("update projects set deleting_at = now() where id = $1")
        .bind(project)
        .execute(&mut *teardown)
        .await
        .expect("mark project deleting");

    let path = format!("/api/projects/{project}/vpc");
    let write = post_json(
        &server,
        &path,
        json!({ "name": "extra-vpc", "spec": {} }),
        Some(&token),
    );
    tokio::pin!(write);
    let timeout = Duration::from_secs(5);
    tokio::select! {
        response = &mut write => panic!("resource write finished before deletion committed: {}", response.status),
        observed = tokio::time::timeout(timeout, wait_for_project_lock(server.pool(), teardown_pid)) => observed.expect("write waits on project lock"),
    }
    teardown.commit().await.expect("commit project deletion");
    let response = tokio::time::timeout(timeout, write)
        .await
        .expect("resource write completes");
    assert_eq!(response.status, StatusCode::CONFLICT, "{}", response.text);
    assert_eq!(response.json()["error"], "the project is being deleted");
}

async fn wait_for_project_lock(pool: &sqlx::PgPool, blocker: i32) {
    loop {
        let blocked: bool = sqlx::query_scalar(
            "select exists (select 1 from pg_stat_activity
             where datname = current_database() and $1 = any(pg_blocking_pids(pid)))",
        )
        .bind(blocker)
        .fetch_one(pool)
        .await
        .expect("inspect project lock");
        if blocked {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn default_provisioning_waits_and_rejects_deletion_without_writes() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let owner = create_user(&server.state, "owner", false).await;
    let pool = server.pool();
    // Reproduce project creation after publishing the row but before seeding.
    let project = nephos_store::projects::create_project(pool, "seed-race", None, owner.id, None)
        .await
        .expect("publish project");
    let mut teardown = pool.begin().await.expect("teardown transaction");
    let teardown_pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *teardown)
        .await
        .expect("teardown connection");
    sqlx::query("update projects set deleting_at = now() where id = $1")
        .bind(project.id)
        .execute(&mut *teardown)
        .await
        .expect("mark project deleting");

    let queue = nephos_engine::queue::Queue::new(pool);
    let seed = nephos_engine::project::create_default_resources(
        pool,
        &queue,
        project.id,
        time::OffsetDateTime::now_utc(),
    );
    tokio::pin!(seed);
    let timeout = Duration::from_secs(5);
    tokio::select! {
        result = &mut seed => panic!("default provisioning finished before deletion committed: {result:?}"),
        observed = tokio::time::timeout(timeout, wait_for_project_lock(pool, teardown_pid)) => {
            observed.expect("default provisioning waits on project lock");
        }
    }
    teardown.commit().await.expect("commit project deletion");
    let error = tokio::time::timeout(timeout, seed)
        .await
        .expect("default provisioning completes")
        .expect_err("default provisioning rejects deletion");
    let api_error = crate::auth::Error::from(error);
    assert_eq!(api_error.status(), StatusCode::CONFLICT);

    let counts: (i64, i64) =
        sqlx::query_as("select (select count(*) from resources), (select count(*) from jobs)")
            .fetch_one(pool)
            .await
            .expect("read resource and job counts");
    assert_eq!(counts, (0, 0));
}

#[tokio::test]
async fn read_in_deleting_project_is_ok() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (_, token) = signed_in(&server, "owner", false).await;
    let path = deleting_project(&server, &token).await;
    let resources = get_json(&server, &format!("{path}/vpc"), Some(&token)).await;
    assert_eq!(resources.status, StatusCode::OK, "{}", resources.text);
    assert_eq!(resources.json()[0]["name"], "default-vpc");
}

#[tokio::test]
async fn admin_write_in_deleting_project_is_409() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (_, owner) = signed_in(&server, "owner", false).await;
    let (_, admin) = signed_in(&server, "admin", true).await;
    let path = deleting_project(&server, &owner).await;
    let renamed = patch_json(&server, &path, json!({ "name": "renamed" }), Some(&admin)).await;
    assert_eq!(renamed.status, StatusCode::CONFLICT, "{}", renamed.text);
    assert_eq!(renamed.json()["error"], "the project is being deleted");
}

#[tokio::test]
async fn delete_project_again_is_allowed() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (user, token) = signed_in(&server, "tae", false).await;
    let id = create_project(&server, &token).await;
    let pool = server.pool();
    let vpc: Uuid =
        sqlx::query_scalar("select id from resources where project_id = $1 and kind = 'vpc'")
            .bind(id)
            .fetch_one(pool)
            .await
            .expect("the default VPC");

    // Asking twice gives the same answer and the same work.
    for _ in 0..2 {
        let deleted = delete_json(&server, &format!("/api/projects/{id}"), Some(&token)).await;
        assert_eq!(deleted.status, StatusCode::ACCEPTED, "{}", deleted.text);
    }

    // The rows stay until their providers delete them.
    let deleting: bool =
        sqlx::query_scalar("select deleting_at is not null from resources where id = $1")
            .bind(vpc)
            .fetch_one(pool)
            .await
            .expect("the VPC is still there");
    assert!(deleting);
    let operations: Vec<(Uuid, Option<Uuid>)> = sqlx::query_as(
        "select id, actor_id from operations where resource_id = $1 and action = 'delete'",
    )
    .bind(vpc)
    .fetch_all(pool)
    .await
    .expect("delete operations");
    assert_eq!(operations.len(), 1, "one delete operation");
    assert_eq!(operations[0].1, Some(user.id));
    let job: Option<Uuid> =
        sqlx::query_scalar("select operation_id from jobs where dedupe_key = $1")
            .bind(format!("reconcile:{vpc}"))
            .fetch_one(pool)
            .await
            .expect("the VPC's job");
    assert_eq!(job, Some(operations[0].0));
    let finalize: i64 = sqlx::query_scalar("select count(*) from jobs where dedupe_key = $1")
        .bind(format!("project-finalize:{id}"))
        .fetch_one(pool)
        .await
        .expect("the finalize job");
    assert_eq!(finalize, 1);
}

#[tokio::test]
async fn user_at_limit_gets_403() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    nephos_store::set_setting(server.pool(), nephos_store::MAX_PROJECTS_PER_USER_KEY, "1")
        .await
        .expect("set the limit");
    let (_, token) = signed_in(&server, "alice", false).await;
    let first = post_json(
        &server,
        "/api/projects",
        json!({ "name": "one" }),
        Some(&token),
    )
    .await;
    assert_eq!(first.status, StatusCode::CREATED, "{}", first.text);
    let second = post_json(
        &server,
        "/api/projects",
        json!({ "name": "two" }),
        Some(&token),
    )
    .await;
    assert_eq!(second.status, StatusCode::FORBIDDEN, "{}", second.text);
    assert_eq!(
        second.json()["error"],
        "you can create at most 1 projects; delete a project or ask an admin"
    );
}

#[tokio::test]
async fn admin_is_not_capped() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    nephos_store::set_setting(server.pool(), nephos_store::MAX_PROJECTS_PER_USER_KEY, "1")
        .await
        .expect("set the limit");
    let (_, token) = signed_in(&server, "root", true).await;
    for name in ["one", "two"] {
        let created = post_json(
            &server,
            "/api/projects",
            json!({ "name": name }),
            Some(&token),
        )
        .await;
        assert_eq!(created.status, StatusCode::CREATED, "{}", created.text);
    }
}

async fn restrict_project_creation(server: &TestServer) {
    nephos_store::set_setting(
        server.pool(),
        "projects.creation",
        r#"{"mode":"admins_only"}"#,
    )
    .await
    .expect("restrict project creation");
}

#[tokio::test]
async fn admins_only_blocks_non_admin_create() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    restrict_project_creation(&server).await;
    let (_, token) = signed_in(&server, "alice", false).await;
    let response = post_json(
        &server,
        "/api/projects",
        json!({ "name": "demo" }),
        Some(&token),
    )
    .await;
    assert_eq!(response.status, StatusCode::FORBIDDEN, "{}", response.text);
}

#[tokio::test]
async fn admins_only_allows_admin_create() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    restrict_project_creation(&server).await;
    let (_, token) = signed_in(&server, "admin", true).await;
    create_project(&server, &token).await;
}

#[tokio::test]
async fn admins_only_owner_can_rename_project() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (_, token) = signed_in(&server, "owner", false).await;
    let id = create_project(&server, &token).await;
    restrict_project_creation(&server).await;

    let renamed = patch_json(
        &server,
        &format!("/api/projects/{id}"),
        json!({ "name": "renamed" }),
        Some(&token),
    )
    .await;
    assert_eq!(renamed.status, StatusCode::OK, "{}", renamed.text);
    assert_eq!(renamed.json()["name"], "renamed");
}

#[tokio::test]
async fn admins_only_owner_can_delete_project() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (_, token) = signed_in(&server, "owner", false).await;
    let id = create_project(&server, &token).await;
    restrict_project_creation(&server).await;

    let path = format!("/api/projects/{id}");
    let deleted = delete_json(&server, &path, Some(&token)).await;
    assert_eq!(deleted.status, StatusCode::ACCEPTED, "{}", deleted.text);
    let gone = get_json(&server, &path, Some(&token)).await;
    assert_eq!(gone.status, StatusCode::NOT_FOUND, "{}", gone.text);
}

#[tokio::test]
async fn admins_only_owner_can_add_and_remove_members() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (_, token) = signed_in(&server, "owner", false).await;
    let member = create_user(&server.state, "member", false).await;
    let id = create_project(&server, &token).await;
    restrict_project_creation(&server).await;

    let path = format!("/api/projects/{id}/members/{}", member.id);
    let added = post_json(&server, &path, json!({ "role": "member" }), Some(&token)).await;
    assert_eq!(added.status, StatusCode::CREATED, "{}", added.text);

    let changed = patch_json(&server, &path, json!({ "role": "viewer" }), Some(&token)).await;
    assert_eq!(changed.status, StatusCode::OK, "{}", changed.text);
    assert_eq!(changed.json()["role"], "viewer");

    let removed = delete_json(&server, &path, Some(&token)).await;
    assert_eq!(removed.status, StatusCode::NO_CONTENT, "{}", removed.text);
}

#[tokio::test]
async fn admins_only_list_projects_still_works() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (_, token) = signed_in(&server, "owner", false).await;
    let id = create_project(&server, &token).await;
    restrict_project_creation(&server).await;

    let list = get_json(&server, "/api/projects", Some(&token)).await;
    assert_eq!(list.status, StatusCode::OK, "{}", list.text);
    assert_eq!(list.json()[0]["id"], id.to_string());
}
