//! Router tests for administrator changes to host capacity and maintenance.

use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use nephos_core::ids::ResourceId;
use nephos_core::kinds::Kind;
use nephos_core::provider::{Outcome, Provider};
use nephos_core::resource::Resource;
use nephos_prov_vm::{VmCtx, VmProvider, row};
use nephos_store::gateways;
use nephos_store::hosts::{self, Host, HostInventory};
use nephos_store::users::{self, NewSession, NewUser};
use nephos_store::{Database, TestDatabase};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use sqlx::PgPool;
use time::{Duration, OffsetDateTime};
use tower::ServiceExt as _;
use uuid::Uuid;

use super::HOST_PATH;

pub(super) const SESSION: &str = "host-update-test-session";

pub(super) struct Server {
    pub(super) app: axum::Router,
    pub(super) pool: PgPool,
    pub(super) host: Uuid,
    _db: TestDatabase,
}

impl Server {
    pub(super) async fn start(is_admin: bool) -> Option<Self> {
        let db = TestDatabase::new()
            .await
            .inspect_err(|error| eprintln!("no test Postgres: {error}"))
            .ok()?;
        let database = Database::connect(db.url())
            .await
            .expect("migrate test database");
        let pool = database.pool().clone();
        let host = hosts::upsert_host(
            &pool,
            &HostInventory {
                pve_node: "node-1".into(),
                cpu_threads: 16,
                memory_mib: 32768,
            },
        )
        .await
        .unwrap();
        let user = users::create(
            &pool,
            None,
            &NewUser {
                username: "tester".into(),
                first_name: "Test".into(),
                last_name: "Person".into(),
                email: None,
                is_admin,
                password_hash: None,
                must_change: false,
            },
        )
        .await
        .unwrap();
        users::create_session(
            &pool,
            &NewSession {
                token_hash: &Sha256::digest(SESSION.as_bytes()),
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
        let app = crate::router(crate::AppState::new(database));
        Some(Self {
            app,
            pool,
            host,
            _db: db,
        })
    }

    async fn request(&self, id: Uuid, body: Body, signed_in: bool) -> (StatusCode, String) {
        let mut request = Request::builder()
            .method(Method::PATCH)
            .uri(HOST_PATH.replace("{id}", &id.to_string()))
            .header(header::CONTENT_TYPE, "application/json");
        if signed_in {
            request = request.header(header::COOKIE, format!("__Host-nephos={SESSION}"));
        }
        let response = self
            .app
            .clone()
            .oneshot(request.body(body).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
        (status, String::from_utf8(bytes.to_vec()).unwrap())
    }

    async fn patch(&self, body: Value) -> (StatusCode, String) {
        self.request(self.host, Body::from(body.to_string()), true)
            .await
    }

    async fn assert_bad_request(&self, body: Value, message: &str) {
        let (status, body) = self.patch(body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap(),
            json!({ "error": message })
        );
    }

    async fn settings(&self) -> Host {
        hosts::list(&self.pool).await.unwrap().remove(0)
    }

    /// Seeds a placed gateway and a VM, optionally running on the same host.
    /// Together they allocate 17 vCPUs and 1344 MiB, including VM overhead.
    async fn seed_capacity(&self, vm_host: Option<Uuid>) -> Uuid {
        sqlx::query_scalar(
            "with project as (insert into projects (name) values ('test') returning id),
             vpc_resource as (
                 insert into resources (project_id, kind, name)
                 select id, 'vpc', 'test-vpc' from project returning id, project_id
             ), vpc as (
                 insert into vpcs (id, vrf_vni, sdn_zone)
                 select id, 6000, 'testvpc' from vpc_resource
             ), children as (
                 insert into resources (project_id, kind, name, parent_id)
                 select project_id, kind, name, id from vpc_resource
                 cross join (values ('gateway', 'test-gateway'), ('subnet', 'test-subnet')) child(kind, name)
                 returning id, parent_id, project_id, kind
             ), gateway as (
                 insert into vpc_gateways (id, vpc_id, host_id, memory_mib)
                 select id, parent_id, $1, 256 from children where kind = 'gateway'
             ), subnet as (
                 insert into subnets (id, vpc_id, cidr, vni, vnet_id)
                 select id, parent_id, '10.10.40.0/24', 6001, 'testnet' from children
                 where kind = 'subnet' returning id
             ), vm_resource as (
                 insert into resources (project_id, kind, name, parent_id)
                 select project_id, 'vm', 'test-vm', id from children where kind = 'subnet'
                 returning id
             ), release as (
                 insert into image_releases (distro, release, display_name)
                 values ('ubuntu', '24.04', 'Ubuntu') returning id
             ), build as (
                 insert into image_builds (release_id, serial, reason)
                 select id, '1', 'new_release' from release returning id
             ), class as (insert into storage_classes (name) values ('test') returning id),
             vmid as (insert into vmids (vmid, purpose) values (10000, 'vm') returning vmid)
             insert into virtual_machines (id, vmid, subnet_id, host_id, image_build_id, vcpu,
                 memory_mib, boot_disk_gib, boot_storage_class_id, mac_address, login_user, power_state)
             select vm_resource.id, vmid.vmid, subnet.id, $2::uuid, build.id, 16,
                    1024, 10, class.id, 'aa:bb:cc:dd:ee:ff', 'ubuntu',
                    case when $2 is null then 'provisioning' else 'running' end::vm_power_state
             from vm_resource, vmid, subnet, build, class returning id",
        )
        .bind(self.host)
        .bind(vm_host)
        .fetch_one(&self.pool)
        .await
        .unwrap()
    }

    async fn allocate_capacity(&self) {
        self.seed_capacity(Some(self.host)).await;
    }

    async fn assert_gateway_host(&self, eligible: bool) {
        let host: Uuid = sqlx::query_scalar("select host_id from vpc_gateways")
            .fetch_one(&self.pool)
            .await
            .unwrap();
        assert_eq!(host, self.host);
        assert!(gateways::host_is_alive(&self.pool, host).await.unwrap());
        assert_eq!(
            gateways::host_is_healthy(&self.pool, host).await.unwrap(),
            eligible
        );
    }
}

#[tokio::test]
async fn non_admin_gets_403() {
    let Some(server) = Server::start(false).await else {
        return;
    };
    let (status, _) = server
        .request(server.host, Body::from(r#"{"maintenance":true}"#), false)
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        server.patch(json!({"maintenance": true})).await.0,
        StatusCode::FORBIDDEN
    );
    assert!(!server.settings().await.maintenance);
}

#[tokio::test]
async fn sets_ratio_and_maintenance() {
    let Some(server) = Server::start(true).await else {
        return;
    };
    server.allocate_capacity().await;
    sqlx::query(
        "update hosts set agent_cert_fingerprint = 'test-agent', agent_seen_at = now() where id = $1",
    )
    .bind(server.host)
    .execute(&server.pool)
    .await
    .unwrap();
    for _ in 0..2 {
        let response = server
            .patch(json!({"cpu_overcommit_ratio": 2.25, "maintenance": true}))
            .await;
        assert_eq!(response, (StatusCode::NO_CONTENT, String::new()));
    }
    let host = server.settings().await;
    assert_eq!(host.cpu_overcommit_ratio, 2.25);
    assert!(host.maintenance);
    assert_eq!(host.cpu_thread_limit, None);
    assert_eq!(host.memory_limit_mib, None);
    server.assert_gateway_host(false).await;
    let state: String =
        sqlx::query_scalar("select power_state::text from virtual_machines where host_id = $1")
            .bind(server.host)
            .fetch_one(&server.pool)
            .await
            .unwrap();
    assert_eq!(state, "running");
    assert_eq!(
        server.patch(json!({"maintenance": false})).await.0,
        StatusCode::NO_CONTENT
    );
    assert!(!server.settings().await.maintenance);
    server.assert_gateway_host(true).await;
}

async fn wait_for_lock_waiters(pool: &PgPool, expected: i64) {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let count: i64 = sqlx::query_scalar(
                "select count(*) from pg_stat_activity
                 where datname = current_database() and wait_event_type = 'Lock'",
            )
            .fetch_one(pool)
            .await
            .unwrap();
            if count == expected {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("workers reached their database locks");
}

#[tokio::test]
async fn vm_placement_rechecks_host_after_admin_patch_commits() {
    let Some(server) = Server::start(true).await else {
        return;
    };
    let pool = &server.pool;
    let id = server.seed_capacity(None).await;
    let vm = row::load(pool, id).await.unwrap().unwrap();
    sqlx::query(
        "insert into host_storages (host_id, pve_storage, storage_class_id, total_bytes, used_bytes)
         values ($1, 'local-lvm', $2, $3, 0)",
    )
    .bind(server.host)
    .bind(vm.spec.boot_storage_class_id)
    .bind(100_i64 << 30)
    .execute(pool)
    .await
    .unwrap();
    let mut resource = Resource::new(
        ResourceId::from_uuid(id),
        vm.spec.project_id,
        Kind::Vm,
        vm.name,
        None,
        vm.spec,
        vm.status,
        None,
        OffsetDateTime::now_utc(),
    )
    .unwrap();
    let config =
        pve_client::Config::new("http://127.0.0.1:9", "nephos@pve!panel", "secret").unwrap();
    let ctx = VmCtx::new(pool.clone(), pve_client::PveClient::new(config).unwrap());
    // Hold the PATCH inside its transaction after it has locked the host.
    sqlx::raw_sql(
        "create function pause_host_patch() returns trigger language plpgsql as $$
             begin perform pg_advisory_xact_lock(346); return new; end;
         $$;
         create trigger pause_host_patch before update of maintenance on hosts
         for each row execute function pause_host_patch()",
    )
    .execute(pool)
    .await
    .unwrap();
    let mut pause = pool.begin().await.unwrap();
    sqlx::query("select pg_advisory_xact_lock(346)")
        .execute(&mut *pause)
        .await
        .unwrap();

    let ((status, body), outcome) =
        tokio::join!(server.patch(json!({"maintenance": true})), async {
            wait_for_lock_waiters(pool, 1).await;
            let (outcome, ()) = tokio::join!(VmProvider.reconcile(&ctx, &mut resource), async {
                wait_for_lock_waiters(pool, 2).await;
                pause.commit().await.unwrap();
            });
            outcome
        },);
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    assert!(matches!(outcome, Outcome::Failed(error)
        if error.hint.as_deref() == Some("host is in maintenance")));
    assert!(
        row::load(pool, id)
            .await
            .unwrap()
            .unwrap()
            .status
            .host_id
            .is_none()
    );
}

#[tokio::test]
async fn sets_the_thread_and_memory_limits() {
    let Some(server) = Server::start(true).await else {
        return;
    };
    server.allocate_capacity().await;
    let (status, body) = server
        .patch(json!({
            "cpu_overcommit_ratio": 2.0, "cpu_thread_limit": 9, "memory_limit_mib": 1344
        }))
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let host = server.settings().await;
    assert_eq!(host.cpu_thread_limit, Some(9));
    assert_eq!(host.memory_limit_mib, Some(1344));
    assert_eq!(host.cpu_overcommit_ratio, 2.0);
}

#[tokio::test]
async fn refuses_a_memory_limit_below_given_out() {
    let Some(server) = Server::start(true).await else {
        return;
    };
    server.allocate_capacity().await;
    server
        .assert_bad_request(
            json!({"memory_limit_mib": 1343, "cpu_overcommit_ratio": 2.0, "maintenance": true}),
            "memory limit too low: 1344 MiB are already given out",
        )
        .await;
    for limit in [-1, 32769] {
        server
            .assert_bad_request(
                json!({"memory_limit_mib": limit}),
                "memory limit must be between 0 and 32768 MiB",
            )
            .await;
    }
    let host = server.settings().await;
    assert_eq!(host.memory_limit_mib, None);
    assert_eq!(host.cpu_overcommit_ratio, 1.5);
    assert!(!host.maintenance);
}

#[tokio::test]
async fn refuses_a_thread_limit_below_given_out() {
    let Some(server) = Server::start(true).await else {
        return;
    };
    server.allocate_capacity().await;
    server
        .assert_bad_request(
            json!({"cpu_thread_limit": 11}),
            "thread limit too low: 17 vCPU are already given out; minimum is 12 threads",
        )
        .await;
    for limit in [0, 17] {
        server
            .assert_bad_request(
                json!({"cpu_thread_limit": limit}),
                "thread limit must be between 1 and 16",
            )
            .await;
    }
    assert_eq!(server.settings().await.cpu_thread_limit, None);
}

#[tokio::test]
async fn refuses_ratio_below_given_out_vcpu() {
    let Some(server) = Server::start(true).await else {
        return;
    };
    server.allocate_capacity().await;
    // 1.064 covers 17 vCPUs at 16 threads before rounding to 1.06.
    for ratio in [1.05, 1.064] {
        server
            .assert_bad_request(
                json!({"cpu_overcommit_ratio": ratio}),
                "ratio too low: 17 vCPU are already given out; minimum is 1.07×",
            )
            .await;
    }
    assert_eq!(
        server.patch(json!({"cpu_thread_limit": 12})).await.0,
        StatusCode::NO_CONTENT
    );
    server
        .assert_bad_request(
            json!({"cpu_overcommit_ratio": 1.07}),
            "ratio too low: 17 vCPU are already given out; minimum is 1.42×",
        )
        .await;
    assert_eq!(
        server
            .patch(json!({"cpu_overcommit_ratio": 1.07, "cpu_thread_limit": 16}))
            .await
            .0,
        StatusCode::NO_CONTENT
    );
}

#[tokio::test]
async fn refuses_ratio_below_one() {
    let Some(server) = Server::start(true).await else {
        return;
    };
    for ratio in [0.99, 10.01] {
        assert_eq!(
            server.patch(json!({"cpu_overcommit_ratio": ratio})).await.0,
            StatusCode::BAD_REQUEST
        );
    }
    assert_eq!(server.settings().await.cpu_overcommit_ratio, 1.5);
}

#[tokio::test]
async fn unknown_host_is_404() {
    let Some(server) = Server::start(true).await else {
        return;
    };
    for body in [r#"{"maintenance":true}"#, r#"{"cpu_overcommit_ratio":2}"#] {
        let (status, _) = server.request(Uuid::now_v7(), Body::from(body), true).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
}

#[tokio::test]
async fn empty_body_is_400() {
    let Some(server) = Server::start(true).await else {
        return;
    };
    let (status, body) = server.request(server.host, Body::empty(), true).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap(),
        json!({"error": "nothing to change"})
    );
    for body in [json!({}), json!({"cpu_thread_limit": null})] {
        server.assert_bad_request(body, "nothing to change").await;
    }
}
