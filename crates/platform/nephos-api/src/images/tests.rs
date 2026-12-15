//! End-to-end tests of the image routes through the real router and a real
//! database.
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
use sqlx::Row;
use tower::ServiceExt as _;
use uuid::Uuid;

use crate::AppState;
use crate::auth::{LOGIN_PATH, hash};

mod copy;
mod upload;

#[tokio::test]
async fn project_images_list_saved_builds_and_show_the_latest_version() {
    let server = TestServer::start().await.expect("test database");
    let (owner, token) = signed_in(&server, "saved-image-owner", false).await;
    let project =
        nephos_store::projects::create_project(server.pool(), "images", None, owner.id, None)
            .await
            .unwrap();
    let release: Uuid = sqlx::query_scalar(
        "insert into image_releases(project_id, distro, release, display_name)
         values ($1, 'custom', 'saved', 'Saved') returning id",
    )
    .bind(project.id)
    .fetch_one(server.pool())
    .await
    .unwrap();
    let mut builds = [Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7()];
    builds.sort_unstable();
    // The two newest versions share a timestamp. The largest ID overall is older.
    sqlx::query(
        "insert into image_builds(id, release_id, serial, reason, pulled_at)
         values ($2, $1, '1', 'saved_vm', now() - interval '1 day'),
                ($3, $1, '2', 'saved_vm', now()), ($4, $1, '3', 'saved_vm', now())",
    )
    .bind(release)
    .bind(builds[2])
    .bind(builds[0])
    .bind(builds[1])
    .execute(server.pool())
    .await
    .unwrap();
    let image = |build| json!({"id": release, "name": "saved", "build_id": build, "test_result": "pending"});
    let path = format!("/api/projects/{}/images", project.id);
    let list = get_json(&server, &path, Some(&token)).await;
    assert_eq!(list.status, StatusCode::OK);
    assert_eq!(
        list.json(),
        json!([image(builds[1]), image(builds[0]), image(builds[2])])
    );
    let detail = get_json(&server, &format!("{path}/{release}"), Some(&token)).await;
    assert_eq!(detail.status, StatusCode::OK);
    assert_eq!(detail.json(), image(builds[1]));
}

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

/// Inserts a source directly into the database and returns its id.
async fn insert_source(pool: &sqlx::PgPool, name: &str) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query(
        "insert into image_sources (id, name, source_kind, distro, track, offered, \
         update_rule, default_login_user, keep_builds, enabled) \
         values ($1, $2, 'ubuntu'::image_source_kind, 'ubuntu', 'lts'::image_track, 3, \
         'releases_security'::update_rule, 'ubuntu', 3, true) \
         returning id",
    )
    .bind(id)
    .bind(name)
    .fetch_one(pool)
    .await
    .expect("insert source")
    .get::<Uuid, _>("id");
    id
}

/// Inserts a release for a source and returns its id.
async fn insert_release(
    pool: &sqlx::PgPool,
    source_id: Uuid,
    release: &str,
    offered: bool,
) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query(
        "insert into image_releases (id, source_id, distro, release, display_name, offered, \
         login_user, keep_builds) \
         values ($1, $2, 'ubuntu', $3, $4, $5, 'ubuntu', 3) \
         returning id",
    )
    .bind(id)
    .bind(source_id)
    .bind(release)
    .bind(format!("Ubuntu {release} LTS"))
    .bind(offered)
    .fetch_one(pool)
    .await
    .expect("insert release")
    .get::<Uuid, _>("id");
    id
}

#[tokio::test]
async fn create_and_list_sources_requires_admin() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (_user, token) = signed_in(&server, "tae", false).await;

    // A non-administrator cannot create a source.
    let response = post_json(
        &server,
        "/api/images/sources",
        json!({
            "name": "ubuntu",
            "source_kind": "ubuntu",
            "distro": "ubuntu",
            "default_login_user": "ubuntu"
        }),
        Some(&token),
    )
    .await;
    assert_eq!(response.status, StatusCode::FORBIDDEN, "{}", response.text);

    // An administrator can.
    let (_admin, admin_token) = signed_in(&server, "admin", true).await;
    let response = post_json(
        &server,
        "/api/images/sources",
        json!({
            "name": "ubuntu",
            "source_kind": "ubuntu",
            "distro": "ubuntu",
            "default_login_user": "ubuntu"
        }),
        Some(&admin_token),
    )
    .await;
    assert_eq!(response.status, StatusCode::CREATED, "{}", response.text);
    let source = response.json();
    assert_eq!(source["name"], "ubuntu");
    assert_eq!(source["source_kind"], "ubuntu");
    assert_eq!(source["track"], "lts");
    assert_eq!(source["offered"], 3);
    let id = source["id"].as_str().expect("an id").to_owned();

    // Listing shows it.
    let list = get_json(&server, "/api/images/sources", Some(&admin_token)).await;
    assert_eq!(list.status, StatusCode::OK, "{}", list.text);
    let names: Vec<Value> = list.json().as_array().expect("an array").to_vec();
    assert!(
        names.iter().any(|s| s["id"] == id),
        "created source listed: {}",
        list.text
    );

    // Getting it works.
    let got = get_json(
        &server,
        &format!("/api/images/sources/{id}"),
        Some(&admin_token),
    )
    .await;
    assert_eq!(got.status, StatusCode::OK, "{}", got.text);
    assert_eq!(got.json()["id"], id);

    // Updating changes the offered count.
    let response = patch_json(
        &server,
        &format!("/api/images/sources/{id}"),
        json!({ "offered": 5 }),
        Some(&admin_token),
    )
    .await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text);
    assert_eq!(response.json()["offered"], 5);

    // Deleting removes it.
    let response = delete_json(
        &server,
        &format!("/api/images/sources/{id}"),
        Some(&admin_token),
    )
    .await;
    assert_eq!(response.status, StatusCode::NO_CONTENT, "{}", response.text);
    let gone = get_json(
        &server,
        &format!("/api/images/sources/{id}"),
        Some(&admin_token),
    )
    .await;
    assert_eq!(gone.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn families_mark_the_default_release() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (_admin, admin_token) = signed_in(&server, "admin", true).await;
    let pool = server.pool();

    let source_id = insert_source(pool, "ubuntu").await;
    let _r2604 = insert_release(pool, source_id, "26.04", true).await;
    let r2404 = insert_release(pool, source_id, "24.04", true).await;

    // Set 24.04 as the default release of the source.
    sqlx::query("update image_sources set default_release_id = $1 where id = $2")
        .bind(r2404)
        .bind(source_id)
        .execute(pool)
        .await
        .expect("set default release");

    let families = get_json(&server, "/api/images/families", Some(&admin_token)).await;
    assert_eq!(families.status, StatusCode::OK, "{}", families.text);
    let bodies: Vec<Value> = families.json().as_array().expect("an array").to_vec();
    assert_eq!(bodies.len(), 2);

    let by_release: Vec<(String, bool)> = bodies
        .iter()
        .map(|b| {
            (
                b["release"].as_str().expect("a release").to_owned(),
                b["is_default"].as_bool().expect("a bool"),
            )
        })
        .collect();
    assert!(
        by_release.iter().any(|(r, d)| r == "26.04" && !*d),
        "26.04 not default: {by_release:?}"
    );
    assert!(
        by_release.iter().any(|(r, d)| r == "24.04" && *d),
        "24.04 is default: {by_release:?}"
    );
}

#[tokio::test]
async fn list_source_releases() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (_admin, admin_token) = signed_in(&server, "admin", true).await;
    let pool = server.pool();

    let source_id = insert_source(pool, "ubuntu").await;
    insert_release(pool, source_id, "26.04", true).await;
    insert_release(pool, source_id, "22.04", false).await;

    let releases = get_json(
        &server,
        &format!("/api/images/sources/{source_id}/releases"),
        Some(&admin_token),
    )
    .await;
    assert_eq!(releases.status, StatusCode::OK, "{}", releases.text);
    let bodies: Vec<Value> = releases.json().as_array().expect("an array").to_vec();
    assert_eq!(bodies.len(), 2);
}

#[tokio::test]
async fn list_builds_returns_empty_until_builds_exist() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (_user, token) = signed_in(&server, "tae", false).await;

    let builds = get_json(&server, "/api/images/builds", Some(&token)).await;
    assert_eq!(builds.status, StatusCode::OK, "{}", builds.text);
    assert_eq!(builds.json().as_array().expect("an array").len(), 0);
}

#[tokio::test]
async fn project_url_import_queues_once_and_stays_private() {
    let Some(mut server) = TestServer::start().await else {
        return;
    };
    server.state.image_import.origin = Some(reqwest::Url::parse("https://example.com").unwrap());
    server.app = crate::router(server.state.clone());
    let (owner, token) = signed_in(&server, "image-owner", false).await;
    let (_, outsider) = signed_in(&server, "image-outsider", false).await;
    let project =
        nephos_store::projects::create_project(server.pool(), "images", None, owner.id, None)
            .await
            .unwrap();
    let path = format!("/api/projects/{}/images", project.id);
    let body = json!({"name": "my-image", "url": "https://example.com/my-image.qcow2", "sha256": "ab".repeat(32)});
    let mut bad = body.clone();
    bad["url"] = json!("https://example.com/my-image.zip");
    let rejected = post_json(&server, &path, bad, Some(&token)).await;
    assert_eq!(
        rejected.status,
        StatusCode::BAD_REQUEST,
        "{}",
        rejected.text
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("select count(*) from jobs")
            .fetch_one(server.pool())
            .await
            .unwrap(),
        0
    );

    let (first, retry) = tokio::join!(
        post_json(&server, &path, body.clone(), Some(&token)),
        post_json(&server, &path, body.clone(), Some(&token))
    );
    assert_eq!(first.status, StatusCode::ACCEPTED, "{}", first.text);
    assert_eq!(retry.status, StatusCode::ACCEPTED, "{}", retry.text);
    let image = first.json();
    assert_eq!(retry.json(), image);
    assert_eq!(image["test_result"], "pending");
    let ids: Vec<String> =
        sqlx::query_scalar("select dedupe_key from jobs where job_type = 'image_import'")
            .fetch_all(server.pool())
            .await
            .unwrap();
    assert_eq!(
        ids,
        [format!(
            "image_import:{}",
            image["build_id"].as_str().unwrap()
        )]
    );

    // Job completion must not let an HTTP retry enqueue the build again.
    sqlx::query("delete from jobs where job_type = 'image_import'")
        .execute(server.pool())
        .await
        .unwrap();
    let completed_retry = post_json(&server, &path, body, Some(&token)).await;
    assert_eq!(completed_retry.status, StatusCode::ACCEPTED);
    assert_eq!(completed_retry.json(), image);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("select count(*) from jobs")
            .fetch_one(server.pool())
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        get_json(&server, &path, Some(&token)).await.json(),
        json!([image.clone()])
    );
    let detail = format!("{path}/{}", image["id"].as_str().unwrap());
    assert_eq!(
        get_json(&server, &detail, Some(&outsider)).await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(get_json(&server, &detail, Some(&token)).await.json(), image);
    assert_eq!(
        get_json(&server, "/api/images/builds", Some(&outsider))
            .await
            .json(),
        json!([])
    );
}
