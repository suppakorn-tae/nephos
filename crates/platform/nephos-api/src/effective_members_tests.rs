//! HTTP-level tests for effective project membership (issue #573).
//!
//! Every test starts the full router over a fresh, migrated database and
//! returns early when no test PostgreSQL is reachable.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use nephos_store::users::{self, NewUser};
use nephos_store::{Database, TestDatabase};
use serde_json::{Value, json};
use tower::ServiceExt as _;
use uuid::Uuid;

use crate::AppState;
use crate::auth::{LOGIN_PATH, hash};

const COOKIE: &str = "__Host-nephos";
const PASSWORD: &str = "correct horse battery";

struct TestServer {
    app: axum::Router,
    state: AppState,
    pool: sqlx::PgPool,
    _database: TestDatabase,
}

impl TestServer {
    async fn start() -> Option<Self> {
        let database = TestDatabase::new().await.ok()?;
        let db = Database::connect(database.url()).await.ok()?;
        let pool = db.pool().clone();
        let state = AppState::new(db);
        let app = crate::router(state.clone());
        Some(Self {
            app,
            state,
            pool,
            _database: database,
        })
    }

    fn pool(&self) -> &sqlx::PgPool {
        &self.pool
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
    headers: axum::http::HeaderMap,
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

fn bearer_request(method: Method, path: &str, body: Option<&Value>, token: &str) -> Request<Body> {
    let mut builder = Request::builder().method(method).uri(path).header(
        header::AUTHORIZATION,
        format!("Bearer {token}")
            .parse::<header::HeaderValue>()
            .expect("a header value"),
    );
    let body = match body {
        Some(value) => {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
            Body::from(serde_json::to_vec(value).expect("a JSON body"))
        }
        None => Body::empty(),
    };
    builder.body(body).expect("a request")
}

async fn call(server: &TestServer, request: Request<Body>) -> TestResponse {
    server.send(request).await
}

async fn get_json(server: &TestServer, path: &str, token: Option<&str>) -> TestResponse {
    call(server, request(Method::GET, path, None, token)).await
}

async fn post_json(
    server: &TestServer,
    path: &str,
    body: Value,
    token: Option<&str>,
) -> TestResponse {
    call(server, request(Method::POST, path, Some(&body), token)).await
}

async fn patch_json(
    server: &TestServer,
    path: &str,
    body: Value,
    token: Option<&str>,
) -> TestResponse {
    call(server, request(Method::PATCH, path, Some(&body), token)).await
}

async fn delete_json(server: &TestServer, path: &str, token: Option<&str>) -> TestResponse {
    call(server, request(Method::DELETE, path, None, token)).await
}

async fn bearer(
    server: &TestServer,
    method: Method,
    path: &str,
    body: Option<&Value>,
    token: &str,
) -> TestResponse {
    call(server, bearer_request(method, path, body, token)).await
}

async fn create_user(state: &AppState, username: &str, is_admin: bool) -> users::User {
    let password_hash = hash(PASSWORD).expect("hash a password");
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

/// A fresh signed-in user and their session cookie value.
async fn signed_in(server: &TestServer, username: &str, is_admin: bool) -> (users::User, String) {
    let user = create_user(&server.state, username, is_admin).await;
    let token = sign_in(server, username, PASSWORD).await;
    (user, token)
}

async fn create_project_api(server: &TestServer, token: &str, name: &str) -> Uuid {
    let created = post_json(
        server,
        "/api/projects",
        json!({ "name": name }),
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

/// Personal API token for a cookie-authenticated session, as a bearer value.
async fn create_api_token(server: &TestServer, cookie: &str) -> String {
    let response = post_json(
        server,
        "/api/profile/tokens",
        json!({ "name": "script", "expires_in_days": 7 }),
        Some(cookie),
    )
    .await;
    assert_eq!(response.status, StatusCode::CREATED, "{}", response.text);
    response.json()["token"]
        .as_str()
        .expect("a token")
        .to_owned()
}

/// Seeds an OIDC identity provider, links `user` to it and grants `role` on
/// `project`, without any manual `project_members` row.
async fn add_oidc_grant(pool: &sqlx::PgPool, user: Uuid, project: Uuid, role: &str) {
    let provider = format!("provider-{}", Uuid::now_v7());
    sqlx::query(
        "with secret as (
             insert into secrets (purpose, key_id, nonce, ciphertext)
             values ('oidc', 'test', repeat('a', 24)::bytea, ''::bytea) returning id
         ), prov as (
             insert into identity_providers (name, issuer_url, client_id, client_secret_id, enabled)
             select $2, 'https://oidc.example.com', 'test-client', id, true from secret returning id
         ), ident as (
             insert into user_identities (user_id, provider_id, subject)
             select $1, id, 'subject-test' from prov returning id
         )
         insert into oidc_project_grants (identity_id, project_id, role)
         select id, $3, $4::project_role from ident",
    )
    .bind(user)
    .bind(&provider)
    .bind(project)
    .bind(role)
    .execute(pool)
    .await
    .expect("seed oidc grant");
}

/// A subnet at `172.16.<octet>.0/24` inside `project`, returning the project id.
async fn used_subnet(
    pool: &sqlx::PgPool,
    project: &str,
    subnet: &str,
    octet: u8,
    member: Option<Uuid>,
) -> Uuid {
    let pid = Uuid::now_v7();
    sqlx::query("insert into projects (id, name) values ($1, $2)")
        .bind(pid)
        .bind(project)
        .execute(pool)
        .await
        .expect("project");
    if let Some(u) = member {
        sqlx::query(
            "insert into project_members (project_id, user_id, role) values ($1, $2, 'owner')",
        )
        .bind(pid)
        .bind(u)
        .execute(pool)
        .await
        .expect("member");
    }
    let vpc = Uuid::now_v7();
    let sub = Uuid::now_v7();
    for (id, kind, name) in [(vpc, "vpc", "vpc-1"), (sub, "subnet", subnet)] {
        sqlx::query("insert into resources (id, project_id, kind, name) values ($1, $2, $3, $4)")
            .bind(id)
            .bind(pid)
            .bind(kind)
            .bind(name)
            .execute(pool)
            .await
            .expect("resource");
    }
    sqlx::query("insert into vpcs (id, kind, vrf_vni, sdn_zone) values ($1, 'vpc', $2, $3)")
        .bind(vpc)
        .bind(1000 + i32::from(octet))
        .bind(format!("nxz{octet:05}"))
        .execute(pool)
        .await
        .expect("vpc");
    sqlx::query(
        "insert into subnets (id, vpc_id, cidr, vni, vnet_id) values ($1, $2, $3::cidr, $4, $5)",
    )
    .bind(sub)
    .bind(vpc)
    .bind(format!("172.16.{octet}.0/24"))
    .bind(i32::from(octet))
    .bind(format!("nxs{octet:05}"))
    .execute(pool)
    .await
    .expect("subnet");
    pid
}

fn member_row(body: &Value, user_id: Uuid) -> Option<&Value> {
    body.as_array()
        .expect("an array")
        .iter()
        .find(|m| m["user_id"] == user_id.to_string())
}

#[tokio::test]
async fn oidc_only_member_sees_project_and_effective_role() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (_owner, owner_token) = signed_in(&server, "owner", false).await;
    let project = create_project_api(&server, &owner_token, "demo").await;
    let (mapped, mapped_token) = signed_in(&server, "mapped", false).await;
    add_oidc_grant(server.pool(), mapped.id, project, "member").await;

    // The project list includes the project through the OIDC grant alone.
    let list = get_json(&server, "/api/projects", Some(&mapped_token)).await;
    assert_eq!(list.status, StatusCode::OK, "{}", list.text);
    let ids: Vec<String> = list
        .json()
        .as_array()
        .expect("an array")
        .iter()
        .map(|p| p["id"].as_str().expect("an id").to_owned())
        .collect();
    assert!(ids.contains(&project.to_string()), "{}", list.text);

    // The detail is accessible to the OIDC-only member.
    let detail = get_json(
        &server,
        &format!("/api/projects/{project}"),
        Some(&mapped_token),
    )
    .await;
    assert_eq!(detail.status, StatusCode::OK, "{}", detail.text);

    // The member list shows exactly one row for the OIDC-only user, with the
    // granted role.
    let members = get_json(
        &server,
        &format!("/api/projects/{project}/members"),
        Some(&owner_token),
    )
    .await;
    assert_eq!(members.status, StatusCode::OK, "{}", members.text);
    let body = members.json();
    let row = member_row(&body, mapped.id).expect("a mapped member row");
    assert_eq!(row["role"], "member");
    let count = members
        .json()
        .as_array()
        .expect("an array")
        .iter()
        .filter(|m| m["user_id"] == mapped.id.to_string())
        .count();
    assert_eq!(count, 1, "a single member row: {}", members.text);
}

#[tokio::test]
async fn strongest_role_wins_when_sources_disagree() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (owner, owner_token) = signed_in(&server, "owner", false).await;
    let project = create_project_api(&server, &owner_token, "demo").await;
    let (mapped, mapped_token) = signed_in(&server, "mapped", false).await;

    // A manual viewer row plus an OIDC owner grant: the OIDC role wins.
    sqlx::query(
        "insert into project_members (project_id, user_id, role, added_by) \
         values ($1, $2, 'viewer'::project_role, $3)",
    )
    .bind(project)
    .bind(mapped.id)
    .bind(owner.id)
    .execute(server.pool())
    .await
    .expect("add manual viewer");
    add_oidc_grant(server.pool(), mapped.id, project, "owner").await;

    let members = get_json(
        &server,
        &format!("/api/projects/{project}/members"),
        Some(&owner_token),
    )
    .await;
    assert_eq!(members.status, StatusCode::OK, "{}", members.text);
    let body = members.json();
    let row = member_row(&body, mapped.id).expect("a mapped member row");
    assert_eq!(row["role"], "owner");

    // An effective owner may write the project.
    let renamed = patch_json(
        &server,
        &format!("/api/projects/{project}"),
        json!({ "name": "renamed" }),
        Some(&mapped_token),
    )
    .await;
    assert_eq!(renamed.status, StatusCode::OK, "{}", renamed.text);
    assert_eq!(renamed.json()["name"], "renamed");
}

#[tokio::test]
async fn address_map_shows_names_only_for_visible_projects() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (ann, ann_token) = signed_in(&server, "ann", false).await;
    let (_, bob_token) = signed_in(&server, "bob", false).await;
    let (_, admin_token) = signed_in(&server, "root", true).await;
    let pool = server.pool();

    let mine = used_subnet(pool, "mine", "web", 5, None).await;
    let _theirs = used_subnet(pool, "theirs", "secret", 6, None).await;
    // `ann` holds an OIDC (derived) grant on "mine" but no manual membership.
    add_oidc_grant(pool, ann.id, mine, "owner").await;

    async fn fetch_map(server: &TestServer, token: &str) -> Value {
        let response = get_json(server, "/api/address-map", Some(token)).await;
        assert_eq!(response.status, StatusCode::OK, "{}", response.text);
        serde_json::from_str::<Value>(&response.text).expect("json")
    }

    // `ann` sees the names of "mine", her OIDC-visible project, but not of
    // "theirs".
    let map = fetch_map(&server, &ann_token).await;
    let rows = map.as_array().expect("array");
    assert_eq!(rows.len(), 256);
    assert_eq!(rows[5]["state"]["state"], "Used");
    assert_eq!(rows[5]["state"]["detail"]["project"], "mine");
    assert_eq!(rows[5]["state"]["detail"]["subnet"], "web");
    let text = rows[6].to_string();
    assert_eq!(rows[6]["state"]["state"], "Used");
    assert!(
        !text.contains("theirs") && !text.contains("secret"),
        "{text}"
    );

    // A non-member sees no names at all.
    let map = fetch_map(&server, &bob_token).await;
    let rows = map.as_array().expect("array");
    let text = rows[5].to_string();
    assert_eq!(rows[5]["state"]["state"], "Used");
    assert!(!text.contains("mine") && !text.contains("web"), "{text}");
    let text = rows[6].to_string();
    assert!(
        !text.contains("theirs") && !text.contains("secret"),
        "{text}"
    );

    // An administrator sees everything.
    let map = fetch_map(&server, &admin_token).await;
    assert_eq!(map[6]["state"]["detail"]["project"], "theirs");
    assert_eq!(map[6]["state"]["detail"]["subnet"], "secret");
}

#[tokio::test]
async fn cookie_and_pat_reflect_revoked_grant_without_new_sign_in() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (_owner, owner_token) = signed_in(&server, "owner", false).await;
    let project = create_project_api(&server, &owner_token, "demo").await;
    let (user, cookie) = signed_in(&server, "user", false).await;
    add_oidc_grant(server.pool(), user.id, project, "viewer").await;

    // The same session cookie and a personal API token both see the project.
    let api_token = create_api_token(&server, &cookie).await;
    for auth in [
        (
            "cookie",
            get_json(&server, "/api/projects", Some(&cookie)).await,
        ),
        (
            "bearer",
            bearer(&server, Method::GET, "/api/projects", None, &api_token).await,
        ),
    ] {
        assert_eq!(auth.1.status, StatusCode::OK, "{}: {}", auth.0, auth.1.text);
        let ids: Vec<String> = auth
            .1
            .json()
            .as_array()
            .expect("an array")
            .iter()
            .map(|p| p["id"].as_str().expect("an id").to_owned())
            .collect();
        assert!(
            ids.contains(&project.to_string()),
            "{}: {}",
            auth.0,
            auth.1.text
        );
        let detail = match auth.0 {
            "cookie" => get_json(&server, &format!("/api/projects/{project}"), Some(&cookie)).await,
            "bearer" => {
                bearer(
                    &server,
                    Method::GET,
                    &format!("/api/projects/{project}"),
                    None,
                    &api_token,
                )
                .await
            }
            _ => unreachable!(),
        };
        assert_eq!(detail.status, StatusCode::OK, "{}: {}", auth.0, detail.text);
    }

    // Revoke the OIDC grant. The very next request with the same cookie and
    // the same bearer token no longer sees the project: no fresh sign-in.
    sqlx::query(
        "delete from oidc_project_grants g \
         using user_identities i \
         where g.identity_id = i.id and i.user_id = $1 and g.project_id = $2",
    )
    .bind(user.id)
    .bind(project)
    .execute(server.pool())
    .await
    .expect("revoke grant");

    for auth in [
        (
            "cookie",
            get_json(&server, "/api/projects", Some(&cookie)).await,
        ),
        (
            "bearer",
            bearer(&server, Method::GET, "/api/projects", None, &api_token).await,
        ),
    ] {
        assert_eq!(auth.1.status, StatusCode::OK, "{}: {}", auth.0, auth.1.text);
        let ids: Vec<String> = auth
            .1
            .json()
            .as_array()
            .expect("an array")
            .iter()
            .map(|p| p["id"].as_str().expect("an id").to_owned())
            .collect();
        assert!(
            !ids.contains(&project.to_string()),
            "{}: {}",
            auth.0,
            auth.1.text
        );
        let detail = match auth.0 {
            "cookie" => get_json(&server, &format!("/api/projects/{project}"), Some(&cookie)).await,
            "bearer" => {
                bearer(
                    &server,
                    Method::GET,
                    &format!("/api/projects/{project}"),
                    None,
                    &api_token,
                )
                .await
            }
            _ => unreachable!(),
        };
        assert_eq!(
            detail.status,
            StatusCode::NOT_FOUND,
            "{}: {}",
            auth.0,
            detail.text
        );
    }
}

#[tokio::test]
async fn member_management_with_oidc_targets() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (_owner, owner_token) = signed_in(&server, "owner", false).await;
    let project = create_project_api(&server, &owner_token, "demo").await;
    let (mapped, _) = signed_in(&server, "mapped", false).await;
    add_oidc_grant(server.pool(), mapped.id, project, "owner").await;

    // An OIDC-only target has no manual row: PATCH and DELETE are 404.
    let patched = patch_json(
        &server,
        &format!("/api/projects/{project}/members/{}", mapped.id),
        json!({ "role": "member" }),
        Some(&owner_token),
    )
    .await;
    assert_eq!(patched.status, StatusCode::NOT_FOUND, "{}", patched.text);
    let deleted = delete_json(
        &server,
        &format!("/api/projects/{project}/members/{}", mapped.id),
        Some(&owner_token),
    )
    .await;
    assert_eq!(deleted.status, StatusCode::NOT_FOUND, "{}", deleted.text);

    // The OIDC-only user can receive a manual grant via POST.
    let added = post_json(
        &server,
        &format!("/api/projects/{project}/members/{}", mapped.id),
        json!({ "role": "member" }),
        Some(&owner_token),
    )
    .await;
    assert_eq!(added.status, StatusCode::CREATED, "{}", added.text);

    // Deleting the manual grant leaves the OIDC grant in effect.
    let removed = delete_json(
        &server,
        &format!("/api/projects/{project}/members/{}", mapped.id),
        Some(&owner_token),
    )
    .await;
    assert_eq!(removed.status, StatusCode::NO_CONTENT, "{}", removed.text);
    let members = get_json(
        &server,
        &format!("/api/projects/{project}/members"),
        Some(&owner_token),
    )
    .await;
    assert_eq!(members.status, StatusCode::OK, "{}", members.text);
    let body = members.json();
    let row = member_row(&body, mapped.id).expect("a mapped member row");
    assert_eq!(row["role"], "owner", "{}", members.text);
    let count = members
        .json()
        .as_array()
        .expect("an array")
        .iter()
        .filter(|m| m["user_id"] == mapped.id.to_string())
        .count();
    assert_eq!(count, 1, "a single member row: {}", members.text);
}

#[tokio::test]
async fn last_manual_owner_guarded_even_with_oidc_owner() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (owner, owner_token) = signed_in(&server, "owner", false).await;
    let project = create_project_api(&server, &owner_token, "demo").await;
    let (mapped, _) = signed_in(&server, "mapped", false).await;
    add_oidc_grant(server.pool(), mapped.id, project, "owner").await; // an OIDC Owner exists

    // Only manual Owners count toward the last-Owner guard.
    let demoted = patch_json(
        &server,
        &format!("/api/projects/{project}/members/{}", owner.id),
        json!({ "role": "viewer" }),
        Some(&owner_token),
    )
    .await;
    assert_eq!(demoted.status, StatusCode::BAD_REQUEST, "{}", demoted.text);
    assert!(demoted.text.contains("last Owner"), "{}", demoted.text);
    let removed = delete_json(
        &server,
        &format!("/api/projects/{project}/members/{}", owner.id),
        Some(&owner_token),
    )
    .await;
    assert_eq!(removed.status, StatusCode::BAD_REQUEST, "{}", removed.text);
    assert!(removed.text.contains("last Owner"), "{}", removed.text);

    // A second manual Owner lifts the guard.
    let (other, _) = signed_in(&server, "other", false).await;
    sqlx::query(
        "insert into project_members (project_id, user_id, role, added_by) \
         values ($1, $2, 'owner'::project_role, $3)",
    )
    .bind(project)
    .bind(other.id)
    .bind(owner.id)
    .execute(server.pool())
    .await
    .expect("add second owner");
    let demoted = patch_json(
        &server,
        &format!("/api/projects/{project}/members/{}", owner.id),
        json!({ "role": "viewer" }),
        Some(&owner_token),
    )
    .await;
    assert_eq!(demoted.status, StatusCode::OK, "{}", demoted.text);
    assert_eq!(demoted.json()["role"], "viewer");
}

#[tokio::test]
async fn oidc_owner_can_delegate_manual_access() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let pool = server.pool();
    let (owner, _) = signed_in(&server, "owner", false).await;
    let project = Uuid::now_v7();
    sqlx::query("insert into projects (id, name, created_by) values ($1, 'demo', $2)")
        .bind(project)
        .bind(owner.id)
        .execute(pool)
        .await
        .expect("seed project");
    let (mapped, mapped_token) = signed_in(&server, "mapped", false).await;
    // `mapped` is an OIDC-only Owner of the project: no manual row at all.
    add_oidc_grant(pool, mapped.id, project, "owner").await;
    let (newbie, _) = signed_in(&server, "newbie", false).await;

    let added = post_json(
        &server,
        &format!("/api/projects/{project}/members/{}", newbie.id),
        json!({ "role": "member" }),
        Some(&mapped_token),
    )
    .await;
    assert_eq!(added.status, StatusCode::CREATED, "{}", added.text);
    assert_eq!(added.json()["role"], "member");

    // The new manual member shows up in the member list.
    let members = get_json(
        &server,
        &format!("/api/projects/{project}/members"),
        Some(&mapped_token),
    )
    .await;
    assert_eq!(members.status, StatusCode::OK, "{}", members.text);
    let body = members.json();
    assert!(member_row(&body, newbie.id).is_some());
    assert_eq!(
        members.json().as_array().expect("an array").len(),
        2,
        "mapped plus newbie",
    );
}
