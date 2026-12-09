//! Tests for `GET /api/admin/overview`: counts, subnet slots and host capacity.
//!
//! Each test starts its own database and returns early when no test PostgreSQL
//! is reachable (the harness prints why).

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use nephos_store::users::{self, NewUser};
use nephos_store::{Database, TestDatabase};
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt as _;
use uuid::Uuid;

use super::OVERVIEW_PATH;
use crate::AppState;
use crate::auth::{LOGIN_PATH, hash};

const PASSWORD: &str = "correct horse battery";

struct Server {
    app: axum::Router,
    pool: PgPool,
    _db: TestDatabase,
}

async fn start() -> Option<Server> {
    let db = TestDatabase::new().await.ok()?;
    let database = Database::connect(db.url()).await.ok()?;
    let pool = database.pool().clone();
    let app = crate::router(AppState::new(database));
    Some(Server { app, pool, _db: db })
}

async fn send(
    app: &axum::Router,
    method: Method,
    path: &str,
    cookie: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, header::HeaderMap, Value) {
    let mut b = Request::builder().method(method).uri(path);
    if let Some(c) = cookie {
        b = b.header(header::COOKIE, format!("__Host-nephos={c}"));
    }
    let body = match body {
        Some(v) => {
            b = b.header(header::CONTENT_TYPE, "application/json");
            Body::from(serde_json::to_vec(&v).unwrap())
        }
        None => Body::empty(),
    };
    let response = app.clone().oneshot(b.body(body).unwrap()).await.unwrap();
    let (status, headers) = (response.status(), response.headers().clone());
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    (
        status,
        headers,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// Creates a user, signs in and returns the session cookie value.
async fn sign_in(server: &Server, username: &str, is_admin: bool) -> String {
    users::create(
        &server.pool,
        None,
        &NewUser {
            username: username.to_owned(),
            first_name: "Test".to_owned(),
            last_name: "Person".to_owned(),
            email: Some(format!("{username}@example.com")),
            is_admin,
            password_hash: Some(hash(PASSWORD).unwrap()),
            must_change: false,
        },
    )
    .await
    .unwrap();
    let (status, headers, _) = send(
        &server.app,
        Method::POST,
        LOGIN_PATH,
        None,
        Some(json!({ "username": username, "password": PASSWORD })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    headers
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find_map(|v| v.strip_prefix("__Host-nephos="))
        .and_then(|v| v.split(';').next())
        .map(str::to_owned)
        .expect("a session cookie")
}

async fn overview(server: &Server) -> Value {
    let cookie = sign_in(server, "admin", true).await;
    let (status, _, body) =
        send(&server.app, Method::GET, OVERVIEW_PATH, Some(&cookie), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

async fn exec(pool: &PgPool, sql: &'static str) {
    sqlx::query(sql).execute(pool).await.expect(sql);
}

/// A project with one live VPC `vpc-<n>` (and its `vpcs` row).
async fn add_vpc(pool: &PgPool, n: i32, deleting: bool) -> (Uuid, Uuid) {
    let project: Uuid = sqlx::query_scalar("insert into projects (name) values ($1) returning id")
        .bind(format!("p{n}"))
        .fetch_one(pool)
        .await
        .unwrap();
    let vpc: Uuid = sqlx::query_scalar(
        "insert into resources (project_id, kind, name, deleting_at) \
         values ($1, 'vpc', $2, case when $3 then now() end) returning id",
    )
    .bind(project)
    .bind(format!("vpc-{n}"))
    .bind(deleting)
    .fetch_one(pool)
    .await
    .unwrap();
    sqlx::query("insert into vpcs (id, vrf_vni, sdn_zone) values ($1, $2, $3)")
        .bind(vpc)
        .bind(6000 + n)
        .bind(format!("z{n}"))
        .execute(pool)
        .await
        .unwrap();
    (project, vpc)
}

async fn add_subnet(pool: &PgPool, project: Uuid, vpc: Uuid, octet: i32) -> Uuid {
    let id: Uuid = sqlx::query_scalar(
        "insert into resources (project_id, kind, name, parent_id) \
         values ($1, 'subnet', $2, $3) returning id",
    )
    .bind(project)
    .bind(format!("s{octet}"))
    .bind(vpc)
    .fetch_one(pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into subnets (id, vpc_id, cidr, vni, vnet_id) values ($1, $2, $3::cidr, $4, $5)",
    )
    .bind(id)
    .bind(vpc)
    .bind(format!("172.16.{octet}.0/24"))
    .bind(7000 + octet)
    .bind(format!("n{octet}"))
    .execute(pool)
    .await
    .unwrap();
    id
}

async fn add_vm(pool: &PgPool, project: Uuid, subnet: Uuid, n: i32, state: &str) {
    exec(
        pool,
        "insert into image_releases (distro, release, display_name) \
         values ('ubuntu', '24.04', 'Ubuntu') on conflict do nothing",
    )
    .await;
    exec(
        pool,
        "insert into image_builds (release_id, serial, reason) \
         select id, '1', 'new_release' from image_releases on conflict do nothing",
    )
    .await;
    exec(
        pool,
        "insert into storage_classes (name) values ('c') on conflict do nothing",
    )
    .await;
    sqlx::query(
        "with r as (insert into resources (project_id, kind, name, parent_id) \
                    values ($1, 'vm', $3, $2) returning id), \
              v as (insert into vmids (vmid, purpose) values ($4, 'vm') returning vmid) \
         insert into virtual_machines (id, vmid, subnet_id, image_build_id, vcpu, memory_mib, \
             boot_disk_gib, boot_storage_class_id, mac_address, login_user, power_state) \
         select r.id, v.vmid, $2, (select id from image_builds limit 1), 1, 512, 10, \
                (select id from storage_classes limit 1), \
                ('aa:bb:cc:00:00:' || lpad(to_hex($4), 2, '0'))::macaddr, 'u', $5::vm_power_state \
         from r, v",
    )
    .bind(project)
    .bind(subnet)
    .bind(format!("vm-{n}"))
    .bind(100 + n)
    .bind(state)
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn non_admin_gets_403() {
    let Some(server) = start().await else { return };
    let (status, _, _) = send(&server.app, Method::GET, OVERVIEW_PATH, None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let cookie = sign_in(&server, "tae", false).await;
    let (status, _, _) = send(&server.app, Method::GET, OVERVIEW_PATH, Some(&cookie), None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn counts_live_resources_only() {
    let Some(server) = start().await else { return };
    let (p1, v1) = add_vpc(&server.pool, 1, false).await;
    add_subnet(&server.pool, p1, v1, 10).await;
    add_vpc(&server.pool, 2, true).await;
    exec(
        &server.pool,
        "update projects set deleting_at = now() where name = 'p2'",
    )
    .await;
    let body = overview(&server).await;
    assert_eq!(body["projects"], 1, "{body}");
    assert_eq!(body["vpcs"], 1);
    assert_eq!(body["subnets"], 1);
    assert_eq!(body["gateways"], 0);
}

#[tokio::test]
async fn vm_counts_split_by_power_state() {
    let Some(server) = start().await else { return };
    let (p, v) = add_vpc(&server.pool, 1, false).await;
    let s = add_subnet(&server.pool, p, v, 10).await;
    for (n, state) in ["running", "running", "stopped", "error"]
        .iter()
        .enumerate()
    {
        add_vm(&server.pool, p, s, n as i32, state).await;
    }
    let body = overview(&server).await;
    assert_eq!(
        body["vms"],
        json!({"total": 4, "running": 2, "stopped": 1, "other": 1})
    );
}

#[tokio::test]
async fn subnet_slots_follow_the_vpc_range() {
    let Some(server) = start().await else { return };
    let (p, v) = add_vpc(&server.pool, 1, false).await;
    for octet in [10, 11, 12] {
        add_subnet(&server.pool, p, v, octet).await;
    }
    let body = overview(&server).await;
    assert_eq!(
        body["subnet_slots"],
        json!({"range": "172.16.0.0/16", "total": 256, "used": 3, "free": 253})
    );
}

#[tokio::test]
async fn host_capacity_uses_ratio_and_reserve() {
    let Some(server) = start().await else { return };
    exec(
        &server.pool,
        "insert into hosts (name, pve_node, cpu_threads, memory_mib) \
         values ('node-1', 'node-1', 32, 131072)",
    )
    .await;
    let body = overview(&server).await;
    let host = &body["hosts"][0];
    assert_eq!(host["name"], "node-1");
    assert_eq!(host["maintenance"], false);
    assert_eq!(host["vcpu_capacity"], 48);
    assert_eq!(host["vcpu_used"], 0);
    assert_eq!(host["memory_capacity_mib"], 128 * 1024 - 4 * 1024);
    assert_eq!(host["memory_used_mib"], 0);
}
