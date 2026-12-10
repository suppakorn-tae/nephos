//! PostgreSQL and HTTP coverage of provisioning statistics and estimates.

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use nephos_store::users::{self, NewSession, NewUser};
use nephos_store::{Database, TestDatabase};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use time::{Duration, OffsetDateTime};
use tower::ServiceExt as _;

use super::*;

async fn database() -> Option<(TestDatabase, Database)> {
    let test = match TestDatabase::new().await {
        Ok(test) => test,
        Err(error) => {
            eprintln!("skipping provisioning stats test: {error}");
            return None;
        }
    };
    let database = Database::connect(test.url()).await.unwrap();
    Some((test, database))
}

async fn session(pool: &PgPool, name: &str, is_admin: bool) -> String {
    let user = users::create(
        pool,
        None,
        &NewUser {
            username: name.into(),
            first_name: "Test".into(),
            last_name: "User".into(),
            email: None,
            is_admin,
            password_hash: None,
            must_change: false,
        },
    )
    .await
    .unwrap();
    let token = Uuid::now_v7().to_string();
    users::create_session(
        pool,
        &NewSession {
            token_hash: &Sha256::digest(&token),
            user_id: user.id,
            source_ip: None,
            user_agent: None,
            expires_at: OffsetDateTime::now_utc() + Duration::hours(1),
        },
        "password",
        None,
    )
    .await
    .unwrap();
    format!("__Host-nephos={token}")
}

async fn bearer_token(app: &Router, cookie: &str) -> String {
    let response = app
        .clone()
        .oneshot(
            Request::post("/api/profile/tokens")
                .header(header::COOKIE, cookie)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"name":"stats-test","expires_in_days":1}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let body = to_bytes(response.into_body(), 1 << 20).await.unwrap();
    let json: Value = serde_json::from_slice(&body).unwrap();
    format!("Bearer {}", json["token"].as_str().unwrap())
}

async fn get(
    app: &Router,
    path: &str,
    credential: Option<(header::HeaderName, &str)>,
) -> (StatusCode, header::HeaderMap, String) {
    let mut request = Request::get(path);
    if let Some((name, value)) = credential {
        request = request.header(name, value);
    }
    let response = app
        .clone()
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let (parts, body) = response.into_parts();
    let body = to_bytes(body, 1 << 20).await.unwrap();
    (
        parts.status,
        parts.headers,
        String::from_utf8(body.to_vec()).unwrap(),
    )
}

async fn seed_catalog(pool: &PgPool) {
    sqlx::raw_sql(
        "insert into image_releases (distro, release, display_name)
         values ('ubuntu', '24.04', 'Ubuntu 24.04');
         insert into image_builds (release_id, serial, reason)
         select id, serial, 'new_release' from image_releases cross join (values ('1'), ('2')) as b(serial);
         insert into hosts (name, pve_node, cpu_threads, memory_mib)
         values ('node-1', 'node-1', 8, 8192), ('node-2', 'node-2', 8, 8192);",
    )
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn statistics_count_successful_runs_within_the_window_and_export_the_same_rows() {
    let Some((_test, database)) = database().await else {
        return;
    };
    let pool = database.pool();
    seed_catalog(pool).await;
    sqlx::raw_sql(
        "insert into operations (resource_kind, resource_name, action, status, finished_at, image_build_id, host_id)
         select f.kind, f.name, f.action, f.status::op_status, now() - f.days * interval '24 hours', b.id, h.id
           from (values
               ('one', 'vm', 'create', 'succeeded', 1, '1', 'node-1'),
               ('two', 'vm', 'create', 'succeeded', 3, '1', 'node-1'),
               ('old', 'vm', 'create', 'succeeded', 31, '1', 'node-1'),
               ('failed', 'vm', 'create', 'failed', 1, '1', 'node-1'),
               ('other-kind', 'vpc', 'create', 'succeeded', 1, '1', 'node-1'),
               ('update', 'vm', 'update', 'succeeded', 1, '1', 'node-1'),
               ('other-build', 'vm', 'create', 'succeeded', 1, '2', 'node-1'),
               ('other-host', 'vm', 'create', 'succeeded', 1, '1', 'node-2')
           ) as f(name, kind, action, status, days, serial, host)
           join image_builds b on b.serial = f.serial join hosts h on h.name = f.host;
         insert into operation_steps (operation_id, seq, name, started_at, finished_at, outcome)
         select o.id, f.seq, f.step, o.finished_at - f.seconds * interval '1 second',
                o.finished_at, f.outcome::step_outcome
           from operations o join (values
               ('one', 0, 'clone', 10, 'ok'), ('one', 1, 'clone', 2, 'ok'),
               ('one', 2, 'clone', 900, 'failed'), ('two', 0, 'clone', 32, 'ok'),
               ('two', 1, 'boot', 4, 'ok'), ('old', 0, 'clone', 900, 'ok'),
               ('failed', 0, 'clone', 900, 'ok'), ('other-kind', 0, 'clone', 900, 'ok'),
               ('update', 0, 'clone', 900, 'ok'), ('other-build', 0, 'clone', 5, 'ok'),
               ('other-host', 0, 'clone', 6, 'ok')
           ) as f(name, seq, step, seconds, outcome) on f.name = o.resource_name;",
    )
    .execute(pool)
    .await
    .unwrap();
    let admin = session(pool, "admin", true).await;
    let viewer = session(pool, "viewer", false).await;
    let app = crate::router(AppState::new(database));
    let viewer_bearer = bearer_token(&app, &viewer).await;
    let admin_bearer = bearer_token(&app, &admin).await;
    let admin_cookie = Some((header::COOKIE, admin.as_str()));
    for path in [STATS_PATH, CSV_PATH] {
        for (credential, status) in [
            (None, StatusCode::UNAUTHORIZED),
            (
                Some((header::COOKIE, viewer.as_str())),
                StatusCode::FORBIDDEN,
            ),
            (
                Some((header::AUTHORIZATION, viewer_bearer.as_str())),
                StatusCode::FORBIDDEN,
            ),
            (
                Some((header::AUTHORIZATION, admin_bearer.as_str())),
                StatusCode::OK,
            ),
        ] {
            let (actual, _, body) = get(&app, path, credential).await;
            assert_eq!(actual, status, "{path}: {body}");
        }
        assert_eq!(
            get(&app, &format!("{path}?days=31"), admin_cookie.clone())
                .await
                .0,
            StatusCode::BAD_REQUEST
        );
    }
    let (status, _, body) = get(&app, STATS_PATH, admin_cookie.clone()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let rows: Vec<Value> = serde_json::from_str(&body).unwrap();
    assert_eq!(rows.len(), 4);
    let clone = &rows[1];
    assert_eq!(clone["image"], "Ubuntu 24.04 (1)");
    assert_eq!(clone["host"], "node-1");
    assert_eq!(clone["step"], "clone");
    assert_eq!(clone["runs"], 2);
    assert_eq!(clone["median_seconds"], 22.0);
    assert_eq!(clone["p95_seconds"], 31.0);

    let (status, headers, body) = get(&app, &format!("{CSV_PATH}?days=2"), admin_cookie).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(headers[header::CONTENT_TYPE], "text/csv; charset=utf-8");
    assert_eq!(
        headers[header::CONTENT_DISPOSITION],
        "attachment; filename=\"provisioning-stats.csv\""
    );
    assert!(body.starts_with("image,host,step,runs,median_seconds,p95_seconds\r\n"));
    assert!(body.contains("\"Ubuntu 24.04 (1)\",\"node-1\",\"clone\",1,12,12\r\n"));
    assert!(!body.contains("\"boot\""));
}

#[tokio::test]
async fn estimate_uses_the_latest_twenty_exact_matches_and_requires_five() {
    let Some((_test, database)) = database().await else {
        return;
    };
    let pool = database.pool();
    seed_catalog(pool).await;
    sqlx::raw_sql(
        "insert into image_releases (distro, release, display_name) values ('debian', '12', 'Debian 12');
         insert into image_builds (release_id, serial, reason)
         select id, '3', 'new_release' from image_releases where distro = 'debian';
         insert into projects (name) values ('example');
         insert into resources (project_id, kind, name)
         select id, 'vpc', 'example-vpc' from projects;
         insert into vpcs (id, vrf_vni, sdn_zone)
         select id, 6000, 'zone1' from resources where kind = 'vpc';
         insert into resources (project_id, kind, name, parent_id)
         select project_id, 'subnet', 'example-subnet', id from resources where kind = 'vpc';
         insert into subnets (id, vpc_id, cidr, vni, vnet_id)
         select id, parent_id, '10.10.40.0/24', 7000, 'subnet1' from resources where kind = 'subnet';
         insert into resources (project_id, kind, name, parent_id)
         select project_id, 'vm', 'example-machine', id from resources where kind = 'subnet';
         insert into vmids (vmid, purpose) values (100, 'vm');
         insert into storage_classes (name) values ('example');
         insert into virtual_machines (id, vmid, subnet_id, image_build_id, vcpu, memory_mib,
                                      boot_disk_gib, boot_storage_class_id, mac_address, login_user)
         select id, 100, parent_id, (select id from image_builds where serial = '1'), 1, 512,
                10, (select id from storage_classes), '02:00:00:00:00:01', 'example'
           from resources where kind = 'vm';
         insert into addons (name, display_name, manifest)
         values ('example-addon', 'Example add-on', 'example');
         insert into vm_addons (vm_id, addon_id, version, tag)
         select v.id, a.id, '1', 'stable' from virtual_machines v cross join addons a;
         insert into operations (project_id, resource_id, resource_kind, resource_name, action)
         select project_id, id, kind, name, 'create' from resources where kind = 'vm';
         insert into operations (resource_kind, resource_name, action, status, image_build_id, created_at, finished_at)
         select 'vm', i::text, 'create', 'succeeded', b.id,
                now() - (i + case when i <= 20 then i else 900 end) * interval '1 second',
                now() - (case when i >= 23 then 0 else i end) * interval '1 second'
           from generate_series(1, 24) i
           join image_builds b on b.serial = case i when 24 then '3' when 1 then '2' else '1' end;
         insert into operation_steps (operation_id, seq, name, started_at, finished_at, outcome)
         select id, 0, 'clone', created_at, finished_at, 'ok' from operations where status = 'succeeded';
         insert into operation_addons (operation_id, addon_id, version)
         select o.id, a.id, case when o.resource_name = '23' then '2' else '1' end
           from operations o cross join addons a where o.status = 'succeeded';",
    )
    .execute(pool)
    .await
    .unwrap();
    let id: Uuid = sqlx::query_scalar("select id from operations where status = 'queued'")
        .fetch_one(pool)
        .await
        .unwrap();
    let admin = session(pool, "admin", true).await;
    let admin_cookie = Some((header::COOKIE, admin.as_str()));
    let app = crate::router(AppState::new(database.clone()));
    let path = format!("/api/operations/{id}");
    let (status, _, body) = get(&app, &path, admin_cookie.clone()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap()["typical_seconds"],
        json!(10.5)
    );

    sqlx::query("delete from operation_addons where operation_id in
        (select id from operations where status = 'succeeded' and resource_name not in ('1', '2', '3', '4'))")
        .execute(database.pool()).await.unwrap();
    let (status, _, body) = get(&app, &path, admin_cookie.clone()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap()["typical_seconds"],
        Value::Null
    );

    sqlx::raw_sql(
        "delete from operation_steps where operation_id =
            (select id from operations where resource_name = '5');
         insert into operation_addons (operation_id, addon_id, version)
         select o.id, a.id, '1'
           from operations o cross join addons a where o.resource_name = '5';",
    )
    .execute(pool)
    .await
    .unwrap();
    let (status, _, body) = get(&app, &path, admin_cookie).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap()["typical_seconds"],
        json!(3.0)
    );
}
