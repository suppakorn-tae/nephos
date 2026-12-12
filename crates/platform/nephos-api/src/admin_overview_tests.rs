//! Tests for the admin overview, per-project usage and quota endpoints.
//!
//! Each test starts its own database and prints a reason if PostgreSQL is unavailable.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use nephos_store::users::{self, NewUser};
use nephos_store::{Database, TestDatabase};
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt as _;
use uuid::Uuid;

use super::{OVERVIEW_PATH, PROJECT_USAGE_PATH};
use crate::AppState;
use crate::auth::{LOGIN_PATH, hash};

const PASSWORD: &str = "correct horse battery";

struct Server {
    app: axum::Router,
    pool: PgPool,
    _db: TestDatabase,
}

async fn start() -> Option<Server> {
    let db = match TestDatabase::new().await {
        Ok(db) => db,
        Err(error) => {
            eprintln!("skipping admin endpoint test: {error}");
            return None;
        }
    };
    let database = Database::connect(db.url())
        .await
        .expect("migrate test database");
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

async fn get_as_admin(server: &Server, path: &str) -> Value {
    let cookie = sign_in(server, "admin", true).await;
    let (status, _, body) = send(&server.app, Method::GET, path, Some(&cookie), None).await;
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
async fn overview_is_admin_only() {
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
    let body = get_as_admin(&server, OVERVIEW_PATH).await;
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
    let body = get_as_admin(&server, OVERVIEW_PATH).await;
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
    let body = get_as_admin(&server, OVERVIEW_PATH).await;
    assert_eq!(
        body["subnet_slots"],
        json!({"range": "172.16.0.0/16", "total": 256, "used": 3, "free": 253})
    );
}

#[tokio::test]
async fn hosts_expose_capacity_settings_and_defaults() {
    let Some(server) = start().await else { return };
    exec(
        &server.pool,
        "insert into hosts (name, pve_node, cpu_threads, memory_mib) \
         values ('node-1', 'node-1', 32, 131072)",
    )
    .await;
    exec(
        &server.pool,
        "insert into hosts (name, pve_node, cpu_threads, memory_mib, \
                            cpu_overcommit_ratio, cpu_thread_limit, memory_limit_mib) \
         values ('node-2', 'node-2', 16, 65536, 1.75, 12, 49152)",
    )
    .await;
    let body = get_as_admin(&server, OVERVIEW_PATH).await;
    let host = &body["hosts"][0];
    assert_eq!(host["name"], "node-1");
    assert_eq!(host["maintenance"], false);
    assert_eq!(host["cpu_overcommit_ratio"], 1.5);
    assert_eq!(host["cpu_thread_limit"], 32);
    assert_eq!(host["cpu_threads"], 32);
    assert_eq!(host["memory_mib"], 131072);
    assert_eq!(host["vcpu_capacity"], 48);
    assert_eq!(host["vcpu_used"], 0);
    assert_eq!(host["memory_capacity_mib"], 128 * 1024 - 4 * 1024);
    assert_eq!(host["memory_used_mib"], 0);
    let configured = &body["hosts"][1];
    assert_eq!(configured["name"], "node-2");
    assert_eq!(configured["cpu_overcommit_ratio"], 1.75);
    assert_eq!(configured["cpu_thread_limit"], 12);
    assert_eq!(configured["cpu_threads"], 16);
    assert_eq!(configured["memory_mib"], 65536);
    assert_eq!(configured["vcpu_capacity"], 21);
    assert_eq!(configured["memory_capacity_mib"], 49152);
}

#[tokio::test]
async fn project_usage_sums_live_vms() {
    let Some(server) = start().await else { return };
    let (p2, v2) = add_vpc(&server.pool, 2, false).await;
    let (p1, v1) = add_vpc(&server.pool, 1, false).await;
    add_vpc(&server.pool, 3, false).await;
    let s1 = add_subnet(&server.pool, p1, v1, 10).await;
    add_subnet(&server.pool, p1, v1, 11).await;
    add_subnet(&server.pool, p1, v1, 12).await;
    let s2 = add_subnet(&server.pool, p2, v2, 20).await;
    add_vm(&server.pool, p1, s1, 0, "running").await;
    add_vm(&server.pool, p1, s1, 1, "stopped").await;
    add_vm(&server.pool, p1, s1, 2, "running").await;
    add_vm(&server.pool, p2, s2, 3, "running").await;
    exec(
        &server.pool,
        "update virtual_machines set vcpu = 3, memory_mib = 1024, boot_disk_gib = 20 \
         where vmid = 101",
    )
    .await;
    exec(
        &server.pool,
        "update resources set deleting_at = now() where name in ('vm-2', 's12')",
    )
    .await;
    exec(
        &server.pool,
        "update projects set deleting_at = now() where name = 'p3'",
    )
    .await;
    exec(
        &server.pool,
        "insert into project_quotas (project_id, max_vcpu, max_memory_mib, max_disk_gib, \
                                    max_vpcs, max_subnets_per_vpc, max_pseudo_public_ips) \
         select id, 8, 4294967296, 100, 3, 4, 2 from projects where name = 'p1'",
    )
    .await;

    assert_eq!(
        get_as_admin(&server, PROJECT_USAGE_PATH).await,
        json!([
            {
                "id": p1, "name": "p1", "vms": 2, "vcpu": 4, "memory_mib": 1536,
                "disk_gib": 30, "vpcs": 1, "subnets": 2, "pseudo_public_ips": 0,
                "quota": {
                    "max_vcpu": 8, "max_memory_mib": 4_294_967_296_i64, "max_disk_gib": 100,
                    "max_vpcs": 3, "max_subnets_per_vpc": 4, "max_pseudo_public_ips": 2,
                },
            },
            {
                "id": p2, "name": "p2", "vms": 1, "vcpu": 1, "memory_mib": 512,
                "disk_gib": 10, "vpcs": 1, "subnets": 1, "pseudo_public_ips": 0, "quota": null,
            },
        ])
    );
}

#[tokio::test]
async fn project_without_quota_row_has_null_quota() {
    let Some(server) = start().await else { return };
    exec(
        &server.pool,
        "insert into projects (name) values ('empty'), ('unlimited')",
    )
    .await;
    exec(
        &server.pool,
        "insert into project_quotas (project_id) select id from projects where name = 'unlimited'",
    )
    .await;

    let body = get_as_admin(&server, PROJECT_USAGE_PATH).await;
    assert_eq!(body[0]["name"], "empty");
    assert_eq!(body[0].get("quota"), Some(&Value::Null));
    for field in [
        "vms",
        "vcpu",
        "memory_mib",
        "disk_gib",
        "vpcs",
        "subnets",
        "pseudo_public_ips",
    ] {
        assert_eq!(body[0][field], 0, "{field}");
    }
    assert_eq!(body[1]["name"], "unlimited");
    assert_eq!(
        body[1]["quota"],
        json!({
            "max_vcpu": null, "max_memory_mib": null, "max_disk_gib": null,
            "max_vpcs": null, "max_subnets_per_vpc": null, "max_pseudo_public_ips": null,
        })
    );
}

#[tokio::test]
async fn project_usage_is_admin_only() {
    let Some(server) = start().await else { return };
    let (status, _, _) = send(&server.app, Method::GET, PROJECT_USAGE_PATH, None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let cookie = sign_in(&server, "member", false).await;
    let (status, _, _) = send(
        &server.app,
        Method::GET,
        PROJECT_USAGE_PATH,
        Some(&cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn scoped_usage_obeys_project_membership() {
    let Some(server) = start().await else { return };
    let member = sign_in(&server, "member", false).await;
    let (project, vpc) = add_vpc(&server.pool, 1, false).await;
    let (other, _) = add_vpc(&server.pool, 2, false).await;
    let subnet = add_subnet(&server.pool, project, vpc, 10).await;
    add_vm(&server.pool, project, subnet, 0, "stopped").await;
    exec(
        &server.pool,
        "insert into project_members (project_id, user_id, role) \
         select p.id, u.id, 'member' from projects p cross join users u \
         where p.name = 'p1' and u.username = 'member'",
    )
    .await;
    exec(
        &server.pool,
        "insert into project_quotas (project_id, max_pseudo_public_ips, max_disk_gib) \
         select id, 2, 100 from projects where name = 'p1'",
    )
    .await;
    exec(&server.pool, "with pool as (\
         insert into ip_pools (name, subnet, range_start, range_end, gateway) \
         values ('test', '192.0.2.0/24', '192.0.2.10', '192.0.2.20', '192.0.2.1') returning id\
         ), ips as (\
         insert into resources (project_id, kind, name, deleting_at) \
         select id, 'ip', 'test-ip', now() from projects returning id, project_id\
         ) insert into pseudo_public_ips (id, pool_id, address) \
         select ips.id, pool.id, case p.name when 'p1' then '192.0.2.10'::inet else '192.0.2.11'::inet end \
         from ips join projects p on p.id = ips.project_id cross join pool").await;

    let path = format!("/api/projects/{project}/usage");
    let (status, _, body) = send(&server.app, Method::GET, &path, Some(&member), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["id"], json!(project));
    assert_eq!(body["vcpu"], 1);
    assert_eq!(body["memory_mib"], 512);
    assert_eq!(body["disk_gib"], 10);
    assert_eq!(body["pseudo_public_ips"], 1);
    assert_eq!(body["quota"]["max_pseudo_public_ips"], 2);
    assert_eq!(body["quota"]["max_vcpu"], Value::Null);

    exec(
        &server.pool,
        "with fixture(project, name, size_gib, deleting) as (values
             ('p1', 'live-volume', 100, false), ('p1', 'deleting-volume', 200, true),
             ('p2', 'other-volume', 300, false)
         ), disks as (
             insert into resources (project_id, kind, name, deleting_at)
             select p.id, 'volume', f.name, case when f.deleting then now() end
             from fixture f join projects p on p.name = f.project returning id, name
         ) insert into volumes (id, size_gib, storage_class_id, serial)
         select d.id, f.size_gib, c.id, f.name
         from disks d join fixture f on f.name = d.name cross join storage_classes c
         where c.name = 'c'",
    )
    .await;
    let (status, _, body) = send(&server.app, Method::GET, &path, Some(&member), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["disk_gib"], 110);
    assert_eq!(body["quota"]["max_disk_gib"], 100);

    let (status, _, _) = send(&server.app, Method::GET, &path, None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _, _) = send(
        &server.app,
        Method::GET,
        PROJECT_USAGE_PATH,
        Some(&member),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    exec(
        &server.pool,
        "update projects set deleting_at = now() where name = 'p1'",
    )
    .await;
    for id in [other, Uuid::now_v7(), project] {
        let path = format!("/api/projects/{id}/usage");
        let (status, _, body) = send(&server.app, Method::GET, &path, Some(&member), None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}: {body}");
    }
}

async fn put_quota(
    server: &Server,
    project: Uuid,
    cookie: Option<&str>,
    quota: Value,
) -> (StatusCode, Value) {
    let (status, _, body) = send(
        &server.app,
        Method::PUT,
        &format!("/api/admin/projects/{project}/quota"),
        cookie,
        Some(quota),
    )
    .await;
    (status, body)
}

#[tokio::test]
async fn sets_a_quota() {
    let Some(server) = start().await else { return };
    let (project, _) = add_vpc(&server.pool, 1, false).await;
    let admin = sign_in(&server, "admin", true).await;
    let quota = json!({
        "max_vcpu": 8, "max_memory_mib": 4_294_967_296_i64, "max_disk_gib": 100,
        "max_vpcs": 3, "max_subnets_per_vpc": 4, "max_pseudo_public_ips": 2,
    });
    let (status, body) = put_quota(&server, project, Some(&admin), quota.clone()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body,
        json!({
            "id": project, "name": "p1", "vms": 0, "vcpu": 0, "memory_mib": 0,
            "disk_gib": 0, "vpcs": 1, "subnets": 0, "pseudo_public_ips": 0, "quota": quota,
        })
    );

    let other_admin = sign_in(&server, "other-admin", true).await;
    for _ in 0..2 {
        let (status, body) = put_quota(
            &server,
            project,
            Some(&other_admin),
            json!({"max_memory_mib": 512, "max_disk_gib": null}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body["quota"],
            json!({
                "max_vcpu": null, "max_memory_mib": 512, "max_disk_gib": null,
                "max_vpcs": null, "max_subnets_per_vpc": null, "max_pseudo_public_ips": null,
            })
        );
    }
    let updated_by: String = sqlx::query_scalar(
        "select u.username from project_quotas q join users u on u.id = q.updated_by
         where q.project_id = $1",
    )
    .bind(project)
    .fetch_one(&server.pool)
    .await
    .unwrap();
    assert_eq!(updated_by, "other-admin");
}

#[tokio::test]
async fn invalid_quota_body_preserves_stored_quota() {
    let Some(server) = start().await else { return };
    let (project, _) = add_vpc(&server.pool, 1, false).await;
    let admin = sign_in(&server, "admin", true).await;
    let (status, before) = put_quota(&server, project, Some(&admin), json!({"max_vcpu": 4})).await;
    assert_eq!(status, StatusCode::OK, "{before}");

    for quota in [
        json!({"max_vcpus": 8}),
        json!([null, null, null, null, null, null]),
    ] {
        let (status, body) = put_quota(&server, project, Some(&admin), quota.clone()).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{quota}: {body}");
        let (status, _, after) = send(
            &server.app,
            Method::GET,
            PROJECT_USAGE_PATH,
            Some(&admin),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{after}");
        assert_eq!(after, json!([before]));
    }
}

#[tokio::test]
async fn all_null_deletes_the_row() {
    let Some(server) = start().await else { return };
    let (project, _) = add_vpc(&server.pool, 1, false).await;
    let admin = sign_in(&server, "admin", true).await;
    let (status, body) = put_quota(&server, project, Some(&admin), json!({"max_vcpu": 8})).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    for quota in [
        json!({
            "max_vcpu": null, "max_memory_mib": null, "max_disk_gib": null,
            "max_vpcs": null, "max_subnets_per_vpc": null, "max_pseudo_public_ips": null,
        }),
        json!({}),
    ] {
        let (status, body) = put_quota(&server, project, Some(&admin), quota).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body.get("quota"), Some(&Value::Null));
    }
    let rows: i64 = sqlx::query_scalar("select count(*) from project_quotas where project_id = $1")
        .bind(project)
        .fetch_one(&server.pool)
        .await
        .unwrap();
    assert_eq!(rows, 0);
}

#[tokio::test]
async fn cap_below_use_is_accepted() {
    let Some(server) = start().await else { return };
    let (project, vpc) = add_vpc(&server.pool, 1, false).await;
    let subnet = add_subnet(&server.pool, project, vpc, 10).await;
    add_vm(&server.pool, project, subnet, 0, "running").await;
    let admin = sign_in(&server, "admin", true).await;
    let (status, body) = put_quota(&server, project, Some(&admin), json!({"max_vcpu": 0})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["vcpu"], 1);
    assert_eq!(body["quota"]["max_vcpu"], 0);
    let power_state: String =
        sqlx::query_scalar("select power_state::text from virtual_machines where vmid = 100")
            .fetch_one(&server.pool)
            .await
            .unwrap();
    assert_eq!(power_state, "running");
}

#[tokio::test]
async fn negative_is_400() {
    let Some(server) = start().await else { return };
    let (project, _) = add_vpc(&server.pool, 1, false).await;
    let admin = sign_in(&server, "admin", true).await;
    for field in [
        "max_vcpu",
        "max_memory_mib",
        "max_disk_gib",
        "max_vpcs",
        "max_subnets_per_vpc",
        "max_pseudo_public_ips",
    ] {
        let (status, body) = put_quota(&server, project, Some(&admin), json!({field: -1})).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{field}: {body}");
    }
}

#[tokio::test]
async fn non_admin_gets_403() {
    let Some(server) = start().await else { return };
    let (project, _) = add_vpc(&server.pool, 1, false).await;
    let member = sign_in(&server, "member", false).await;
    let quota = json!({"max_vcpu": 8});
    let (status, _) = put_quota(&server, project, None, quota.clone()).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _) = put_quota(&server, project, Some(&member), quota).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn unknown_or_deleting_project_is_404() {
    let Some(server) = start().await else { return };
    let (deleting, _) = add_vpc(&server.pool, 1, false).await;
    exec(&server.pool, "update projects set deleting_at = now()").await;
    let admin = sign_in(&server, "admin", true).await;
    for project in [Uuid::now_v7(), deleting] {
        for quota in [json!({"max_vcpu": 8}), json!({})] {
            let (status, body) = put_quota(&server, project, Some(&admin), quota).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{project}: {body}");
            assert_eq!(body["error"], "no active project has this id");
        }
    }
}
