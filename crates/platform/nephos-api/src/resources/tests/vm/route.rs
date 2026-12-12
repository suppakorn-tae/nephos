//! Published route tests through the generic API and real subtype stores.

use super::*;
use crate::resources::RouteSpecStore;
use std::time::Duration;

struct RouteWorld {
    server: TestServer,
    token: String,
    project: Uuid,
    vm: Uuid,
    subnet: Uuid,
    custom_zone: Uuid,
}

impl RouteWorld {
    async fn start() -> Option<Self> {
        let server = TestServer::start_with_specs(|pool| {
            KindSpecs::new()
                .with(Arc::new(VmSpecStore::new(pool.clone())))
                .with(Arc::new(RouteSpecStore))
        })
        .await;
        assert!(
            server.is_some() || std::env::var_os("NEPHOS_TEST_ADMIN_URL").is_none(),
            "route tests require the configured PostgreSQL server"
        );
        let server = server?;
        let (_, token) = signed_in(&server, "route-user", false).await;
        let project = project(&server, &token).await;
        let world = seed_vm_world(server.pool(), project).await;
        let vm = post_json(
            &server,
            &format!("/api/projects/{project}/vm"),
            vm_body(&world),
            Some(&token),
        )
        .await;
        expect_status(&vm, StatusCode::ACCEPTED);
        let vm = uuid_of(&vm.json(), "resource_id");
        let custom_zone = sqlx::query_scalar(
            "with secret as (
                insert into secrets (purpose, key_id, nonce, ciphertext)
                values ('cf_token', 'test', decode(repeat('00',24),'hex'), ''::bytea)
                returning id
             ), conn as (
                insert into cloudflare_connections (name, account_id, api_token_id)
                select 'test', 'test-account', id from secret returning id
             ), default_zone as (
                insert into cloudflare_zones (connection_id, cf_zone_id, name, is_default)
                select id, 'default-zone', 'apps.example.com', true from conn
             )
             insert into cloudflare_zones (connection_id, cf_zone_id, name)
             select id, 'custom-zone', 'services.example.com' from conn returning id",
        )
        .fetch_one(server.pool())
        .await
        .unwrap();
        Some(Self {
            server,
            token,
            project,
            vm,
            subnet: world.subnet,
            custom_zone,
        })
    }

    fn path(&self) -> String {
        format!("/api/projects/{}/route", self.project)
    }

    async fn publish(&self, name: &str, port: u16, hostname: Option<&str>) -> TestResponse {
        post_json(
            &self.server,
            &self.path(),
            json!({"name": name, "spec": {"vm_id": self.vm, "port": port, "hostname": hostname}}),
            Some(&self.token),
        )
        .await
    }

    async fn counts(&self) -> (i64, i64, i64, i64) {
        sqlx::query_as(
            "select (select count(*) from resources where kind = 'route'),
                    (select count(*) from public_routes),
                    (select count(*) from endpoints),
                    (select count(*) from operations where resource_kind = 'route')",
        )
        .fetch_one(self.server.pool())
        .await
        .unwrap()
    }
}

fn expect_status(response: &TestResponse, expected: StatusCode) {
    assert_eq!(response.status, expected, "{}", response.text);
}

#[tokio::test]
async fn publishes_default_name_and_owns_route_under_vm() {
    let Some(world) = RouteWorld::start().await else {
        return;
    };
    let created = world.publish("publish", 8080, None).await;
    expect_status(&created, StatusCode::ACCEPTED);
    let route_id = uuid_of(&created.json(), "resource_id");
    let path = format!("{}/{route_id}", world.path());
    let detail = get_json(&world.server, &path, Some(&world.token)).await;
    expect_status(&detail, StatusCode::OK);
    assert_eq!(
        detail.json()["spec"],
        json!({"vm_id": world.vm, "port": 8080, "hostname": "web-alpha.apps.example.com"}),
    );
    assert_eq!(detail.json()["parent_id"], world.vm.to_string());
    assert_eq!(world.counts().await, (1, 1, 1, 1));
    let changed = patch_json(
        &world.server,
        &path,
        json!({"spec": {"hostname": "changed.apps.example.com"}}),
        Some(&world.token),
    )
    .await;
    assert_eq!(changed.status, StatusCode::CONFLICT);
    let deleted = delete_json(&world.server, &path, Some(&world.token)).await;
    expect_status(&deleted, StatusCode::ACCEPTED);
}

#[tokio::test]
async fn accepts_custom_hostname_only_under_an_allowed_zone_and_reuses_endpoint() {
    let Some(world) = RouteWorld::start().await else {
        return;
    };
    let denied = world
        .publish("unlisted", 80, Some("app.services.example.com"))
        .await;
    expect_status(&denied, StatusCode::UNPROCESSABLE_ENTITY);
    nephos_store::cloudflare::set_project_zones(
        world.server.pool(),
        world.project,
        &[world.custom_zone],
    )
    .await
    .unwrap();
    for zone in [
        None,
        Some("app.apps.example.com"),
        Some("app.notservices.example.com"),
    ] {
        let denied = world.publish("forbidden", 80, zone).await;
        expect_status(&denied, StatusCode::UNPROCESSABLE_ENTITY);
    }
    assert_eq!(world.counts().await, (0, 0, 0, 0));
    for (name, hostname) in [
        ("one", "App.Services.Example.Com"),
        ("two", "other.services.example.com"),
    ] {
        let created = world.publish(name, 80, Some(hostname)).await;
        expect_status(&created, StatusCode::ACCEPTED);
    }
    let stored: Vec<(Uuid, String)> =
        sqlx::query_as("select zone_id, hostname from public_routes order by hostname")
            .fetch_all(world.server.pool())
            .await
            .unwrap();
    assert_eq!(
        stored,
        [
            (world.custom_zone, "app.services.example.com".to_owned()),
            (world.custom_zone, "other.services.example.com".to_owned()),
        ],
    );
    assert_eq!(world.counts().await, (2, 2, 1, 2));
}

#[tokio::test]
async fn rejects_invalid_port_wrong_project_and_mismatched_parent_without_writes() {
    let Some(world) = RouteWorld::start().await else {
        return;
    };
    for port in [0, 65536] {
        let response = post_json(
            &world.server,
            &world.path(),
            json!({"spec": {"vm_id": world.vm, "port": port}}),
            Some(&world.token),
        )
        .await;
        expect_status(&response, StatusCode::UNPROCESSABLE_ENTITY);
    }
    let other = post_json(
        &world.server,
        "/api/projects",
        json!({"name": "beta"}),
        Some(&world.token),
    )
    .await;
    let other = uuid_of(&other.json(), "id");
    let response = post_json(
        &world.server,
        &format!("/api/projects/{other}/route"),
        json!({"spec": {"vm_id": world.vm, "port": 80}}),
        Some(&world.token),
    )
    .await;
    expect_status(&response, StatusCode::UNPROCESSABLE_ENTITY);
    let response = post_json(
        &world.server,
        &world.path(),
        json!({"parent_id": world.subnet, "spec": {"vm_id": world.vm, "port": 80}}),
        Some(&world.token),
    )
    .await;
    expect_status(&response, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(world.counts().await, (0, 0, 0, 0));
}

// Pause requests after optimistic validation, directly at the transactional
// policy lock. No timing assumption is needed to trigger either race.
async fn wait_for_pending_route_writes(pool: &PgPool, count: i64) {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let waiting: i64 = sqlx::query_scalar(
                "select count(*) from pg_locks
                 where database = (select oid from pg_database where datname = current_database())
                   and relation = 'cloudflare_zones'::regclass and mode = 'ShareLock'
                   and not granted",
            )
            .fetch_one(pool)
            .await
            .unwrap();
            if waiting == count {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("route writes reached the transactional zone lock");
}

async fn hold_zone_write_lock(pool: &PgPool) -> sqlx::Transaction<'static, sqlx::Postgres> {
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("lock table cloudflare_zones in share row exclusive mode")
        .execute(&mut *tx)
        .await
        .unwrap();
    tx
}

#[tokio::test]
async fn concurrent_hostname_conflict_leaves_no_losing_resource_endpoint_or_operation() {
    let Some(world) = RouteWorld::start().await else {
        return;
    };
    let lock = hold_zone_write_lock(world.server.pool()).await;
    let requests = async {
        tokio::join!(
            world.publish("first", 1234, Some("app.apps.example.com")),
            world.publish("second", 5678, Some("APP.APPS.EXAMPLE.COM")),
        )
    };
    tokio::pin!(requests);
    tokio::select! {
        _ = wait_for_pending_route_writes(world.server.pool(), 2) => {}
        _ = &mut requests => panic!("requests unexpectedly finished before their zone lock"),
    }
    lock.commit().await.unwrap();
    let (a, b) = requests.await;
    let mut statuses = [a.status, b.status];
    statuses.sort();
    assert_eq!(
        statuses,
        [StatusCode::ACCEPTED, StatusCode::CONFLICT],
        "{}\n{}",
        a.text,
        b.text
    );
    assert_eq!(world.counts().await, (1, 1, 1, 1));
}

#[tokio::test]
async fn concurrent_allow_list_replacement_is_rechecked_before_route_write() {
    let Some(world) = RouteWorld::start().await else {
        return;
    };
    let mut change = hold_zone_write_lock(world.server.pool()).await;
    let request = world.publish("publish", 80, None);
    tokio::pin!(request);
    tokio::select! {
        _ = wait_for_pending_route_writes(world.server.pool(), 1) => {}
        _ = &mut request => panic!("request unexpectedly finished before its zone lock"),
    }
    sqlx::query("insert into project_cloudflare_zones (project_id, zone_id) values ($1, $2)")
        .bind(world.project)
        .bind(world.custom_zone)
        .execute(&mut *change)
        .await
        .unwrap();
    change.commit().await.unwrap();
    let denied = request.await;
    expect_status(&denied, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(world.counts().await, (0, 0, 0, 0));
}
