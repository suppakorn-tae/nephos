//! Exercise adoption routes with migrated Postgres and a read-only mock provider.

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Method, Request, header},
};
use nephos_prov_vm::AdoptionReader;
use nephos_store::{
    Database, TestDatabase,
    users::{self, NewSession, NewUser},
};
use pve_client::{AdoptionCandidate, AdoptionSourceIdentity};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use time::{Duration, OffsetDateTime};
use tower::ServiceExt as _;

use super::*;

const SESSION: &str = "adoption-test-session";

#[derive(Default)]
struct Reader {
    offline: AtomicBool,
    anonymous_source: AtomicBool,
}

#[async_trait::async_trait]
impl AdoptionReader for Reader {
    async fn candidates(&self) -> nephos_prov_vm::Result<Vec<AdoptionCandidate>> {
        Ok(self.candidate(9001).await?.into_iter().collect())
    }

    async fn candidate(&self, vmid: u32) -> nephos_prov_vm::Result<Option<AdoptionCandidate>> {
        self.check_adoption_ready().await?;
        Ok((vmid == 9001 || vmid == 9002).then(|| AdoptionCandidate {
            vmid,
            name: None,
            node: "node-1".into(),
            status: "running".into(),
            cores: Some(2),
            vcpu: Some(4),
            memory_mib: Some(4096),
            disks: [("scsi0".into(), "local:vm-9001-disk-0,size=20G".into())].into(),
            nics: [("net0".into(), "virtio=02:00:00:00:00:01,bridge=old".into())].into(),
            identity: (!self.anonymous_source.load(Ordering::Relaxed)).then(|| {
                AdoptionSourceIdentity {
                    smbios_uuid: Uuid::from_u128(1),
                    config_digest: "a".repeat(40),
                }
            }),
        }))
    }

    async fn check_adoption_ready(&self) -> nephos_prov_vm::Result<()> {
        if self.offline.load(Ordering::Relaxed) {
            return Err(nephos_prov_vm::Error::NoProxmoxConnection);
        }
        Ok(())
    }

    fn vmid_min(&self) -> u32 {
        20_000
    }
}

struct Server {
    app: Router,
    db: Database,
    reader: Arc<Reader>,
    _db: TestDatabase,
}

impl Server {
    async fn new(admin: bool, mock: bool) -> Option<Self> {
        let test = TestDatabase::new()
            .await
            .inspect_err(|error| eprintln!("no test Postgres: {error}"))
            .ok()?;
        let db = Database::connect(test.url()).await.unwrap();
        let user = users::create(
            db.pool(),
            None,
            &NewUser {
                username: "tester".into(),
                first_name: "Test".into(),
                last_name: "Person".into(),
                email: None,
                is_admin: admin,
                password_hash: None,
                must_change: false,
            },
        )
        .await
        .unwrap();
        users::create_session(
            db.pool(),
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
        let reader = Arc::new(Reader::default());
        let secrets = nephos_store::secrets::SecretStore::from_json(br#"{"version":1,"active_key_id":"test","keys":{"test":"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="}}"#).unwrap();
        let mut state = AppState::new(db.clone()).with_secrets_for_test(Some(secrets));
        if mock {
            state = state.with_adoption_reader(reader.clone());
        }
        Some(Self {
            app: crate::router(state),
            db,
            reader,
            _db: test,
        })
    }

    fn pool(&self) -> &PgPool {
        self.db.pool()
    }

    async fn request(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
        signed_in: bool,
    ) -> (StatusCode, Value) {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header(header::CONTENT_TYPE, "application/json");
        if signed_in {
            request = request.header(header::COOKIE, format!("__Host-nephos={SESSION}"));
        }
        let body = body.map_or_else(Body::empty, |json| Body::from(json.to_string()));
        let response = self
            .app
            .clone()
            .oneshot(request.body(body).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    async fn start(&self, body: Value) -> (StatusCode, Value) {
        self.request(Method::POST, ADOPTIONS, Some(body), true)
            .await
    }

    async fn decide(&self, adoption: Uuid, decision: Decision) -> (StatusCode, Value) {
        let path = match decision {
            Decision::Confirm => CONFIRM,
            Decision::Rollback => ROLLBACK,
        };
        self.request(
            Method::POST,
            &path.replace("{id}", &adoption.to_string()),
            None,
            true,
        )
        .await
    }

    async fn fixture(&self) -> Value {
        let pool = self.pool();
        let project: Uuid =
            sqlx::query_scalar("insert into projects (name) values ('test') returning id")
                .fetch_one(pool)
                .await
                .unwrap();
        let vpc = Uuid::now_v7();
        let subnet = Uuid::now_v7();
        sqlx::query(
            "insert into resources (id, project_id, kind, name, phase) values
             ($1, $3, 'vpc', 'vpc-1', 'ready'), ($2, $3, 'subnet', 'subnet-1', 'ready')",
        )
        .bind(vpc)
        .bind(subnet)
        .bind(project)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query("insert into vpcs (id, vrf_vni, sdn_zone) values ($1, 1, 'zone1')")
            .bind(vpc)
            .execute(pool)
            .await
            .unwrap();
        sqlx::query(
            "insert into subnets (id, vpc_id, cidr, vni, vnet_id)
             values ($1, $2, '10.10.40.0/24', 101, 'vnet1')",
        )
        .bind(subnet)
        .bind(vpc)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "with host as (
                 insert into hosts (name, pve_node, cpu_threads, memory_mib)
                 values ('node-1', 'node-1', 8, 16384) returning id
             ), storage as (
                 insert into storage_classes (name) values ('fast') returning id
             )
             insert into host_storages (host_id, pve_storage, storage_class_id)
             select host.id, 'local', storage.id from host, storage",
        )
        .execute(pool)
        .await
        .unwrap();
        json!({ "project_id": project, "subnet_id": subnet, "source_vmid": 9001, "name": "adopted" })
    }

    async fn prepare(&self, id: Uuid) {
        sqlx::query(
            "with vm as (
                 update virtual_machines set private_ip = '10.10.40.3',
                     pve_task_upid = 'UPID:node-1:0003A2F1:00F4B5C2:6750A1B3:qmclone:9001:nephos@pve!panel:'
                 where id = (select vm_id from adoptions where id = $1)
             )
             update adoptions set status = 'awaiting_confirm', copy_smbios_uuid = $2,
                 copy_vmgenid = $3 where id = $1",
        ).bind(id).bind(Uuid::from_u128(2).to_string()).bind(Uuid::from_u128(3).to_string())
            .execute(self.pool()).await.unwrap();
    }
}

fn uuid(response: &Value, field: &str) -> Uuid {
    response[field].as_str().unwrap().parse().unwrap()
}

#[tokio::test]
async fn all_routes_require_an_admin_session() {
    let Some(server) = Server::new(false, false).await else {
        return;
    };
    for (method, path) in [
        (Method::GET, CANDIDATES.into()),
        (Method::POST, ADOPTIONS.into()),
        (Method::POST, CONFIRM.replace("{id}", "invalid")),
        (Method::POST, ROLLBACK.replace("{id}", "invalid")),
    ] {
        assert_eq!(
            server.request(method.clone(), &path, None, false).await.0,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            server.request(method, &path, None, true).await.0,
            StatusCode::FORBIDDEN
        );
    }
}

#[tokio::test]
async fn an_admin_bearer_token_cannot_make_a_decision() {
    let Some(server) = Server::new(true, true).await else {
        return;
    };
    let user: Uuid = sqlx::query_scalar("select id from users where username = 'tester'")
        .fetch_one(server.pool())
        .await
        .unwrap();
    let token = format!("nph_{}", "A".repeat(43));
    users::create_api_token(
        server.pool(),
        user,
        &Sha256::digest(SESSION.as_bytes()),
        "adoption",
        &Sha256::digest(token.as_bytes()),
        1,
    )
    .await
    .unwrap()
    .unwrap();
    let response = server
        .app
        .clone()
        .oneshot(
            Request::post(ROLLBACK.replace("{id}", &Uuid::now_v7().to_string()))
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn refuses_a_cross_origin_decision_with_a_session_cookie() {
    let Some(server) = Server::new(true, true).await else {
        return;
    };
    let response = server
        .app
        .clone()
        .oneshot(
            Request::post(ROLLBACK.replace("{id}", &Uuid::now_v7().to_string()))
                .header(header::HOST, "panel.example.com")
                .header(header::ORIGIN, "https://app.example.com")
                .header(header::COOKIE, format!("__Host-nephos={SESSION}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn returns_503_without_a_usable_connection() {
    let Some(server) = Server::new(true, false).await else {
        return;
    };
    assert_eq!(
        server.request(Method::GET, CANDIDATES, None, true).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    let body = server.fixture().await;
    assert_eq!(
        server.start(body.clone()).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );

    let reader = server.reader.clone();
    let app = crate::router(AppState::new(server.db.clone()).with_adoption_reader(reader.clone()));
    let server = Server { app, ..server };
    let (status, accepted) = server.start(body).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    reader.offline.store(true, Ordering::Relaxed);
    assert_eq!(
        server
            .decide(uuid(&accepted, "adoption_id"), Decision::Rollback)
            .await
            .0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    let decisions: i64 =
        sqlx::query_scalar("select count(*) from adoptions where decision is not null")
            .fetch_one(server.pool())
            .await
            .unwrap();
    assert_eq!(decisions, 0);
}

#[tokio::test]
async fn admission_reserves_a_stopped_vm_and_one_prepare_job() {
    let Some(server) = Server::new(true, true).await else {
        return;
    };
    let (status, candidates) = server.request(Method::GET, CANDIDATES, None, true).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        candidates,
        json!([{
            "vmid": 9001, "name": null, "node": "node-1", "status": "running",
            "cores": 2, "memory_mib": 4096, "disks": {"scsi0": "local:vm-9001-disk-0,size=20G"},
            "nics": {"net0": "virtio=02:00:00:00:00:01,bridge=old"}
        }])
    );
    let body = server.fixture().await;
    let (status, accepted) = server.start(body.clone()).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    let operation = uuid(&accepted, "operation_id");
    let adoption = uuid(&accepted, "adoption_id");
    let reserved: (Uuid, i32, String, bool) = sqlx::query_as(
        "select r.id, v.vmid, a.source_node, v.image_build_id is null and v.desired_power = 'stopped'
                and r.phase = 'pending' and host(v.private_ip) = '10.10.40.3'
         from jobs j join resources r on r.id = j.resource_id join operations o on o.id = j.operation_id
         join virtual_machines v on v.id = r.id join adoptions a on a.vm_id = v.id
         where o.id = $1 and a.id = $2 and o.action = 'adoption_prepare'",
    ).bind(operation).bind(adoption).fetch_one(server.pool()).await.unwrap();
    assert_eq!(
        (reserved.1, reserved.2.as_str(), reserved.3),
        (20_000, "node-1", true)
    );
    assert_eq!(server.start(body.clone()).await.0, StatusCode::CONFLICT);
    assert_eq!(
        server.decide(adoption, Decision::Confirm).await.0,
        StatusCode::CONFLICT
    );

    let path = format!(
        "/api/projects/{}/vm/{}",
        uuid(&body, "project_id"),
        reserved.0
    );
    assert_eq!(
        server
            .request(
                Method::PATCH,
                &path,
                Some(json!({"name": "new-name"})),
                true
            )
            .await
            .0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("select count(*) from jobs")
            .fetch_one(server.pool())
            .await
            .unwrap(),
        1
    );
}

#[tokio::test]
async fn admission_publishes_the_pending_vm_in_gateway_config() {
    let Some(server) = Server::new(true, true).await else {
        return;
    };
    let body = server.fixture().await;
    let gateway: Uuid = sqlx::query_scalar(
        "insert into resources (project_id, kind, name)
         values ($1, 'gateway', 'gateway-1') returning id",
    )
    .bind(uuid(&body, "project_id"))
    .fetch_one(server.pool())
    .await
    .unwrap();
    sqlx::query(
        "with host as (
             update hosts set agent_cert_fingerprint = 'fp-node-1', config_version = 7
             where pve_node = 'node-1' returning id
         ), slot as (
             insert into vmids (vmid, purpose) values (10001, 'gateway') returning vmid
         )
         insert into vpc_gateways (id, vpc_id, ct_vmid, host_id)
         select $1, s.vpc_id, slot.vmid, host.id from subnets s, host, slot where s.id = $2",
    )
    .bind(gateway)
    .bind(uuid(&body, "subnet_id"))
    .execute(server.pool())
    .await
    .unwrap();

    let (status, accepted) = server.start(body).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    let vm_id: Uuid = sqlx::query_scalar("select vm_id from adoptions where id = $1")
        .bind(uuid(&accepted, "adoption_id"))
        .fetch_one(server.pool())
        .await
        .unwrap();
    let response = server
        .app
        .clone()
        .oneshot(
            Request::get(crate::agents::CONFIG_PATH)
                .extension(crate::agents::ClientCertFingerprint("fp-node-1".into()))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
    let config: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(status, StatusCode::OK, "{config}");
    assert_eq!(config["version"], 8, "{config}");
    assert_eq!(
        config["gateways"][0]["reservations"],
        json!([{
            "vm_id": vm_id,
            "mac_address": nephos_prov_vm::MacAddress::from_uuid(vm_id).as_str(),
            "address": "10.10.40.3",
            "hostname": "adopted"
        }])
    );
}

#[tokio::test]
async fn concurrent_admissions_reserve_the_last_address_without_leaks() {
    let Some(server) = Server::new(true, true).await else {
        return;
    };
    let first = server.fixture().await;
    let project = uuid(&first, "project_id");
    let subnet = uuid(&first, "subnet_id");
    sqlx::query(
        "with ids as (select n, gen_random_uuid() as id from generate_series(3, 253) n),
         resources_inserted as (
           insert into resources (id, project_id, kind, name)
           select id, $1, 'vm', 'occupied-' || n from ids returning id
         ), vmids_inserted as (
           insert into vmids (vmid, purpose) select 30000 + n, 'vm' from ids returning vmid
         )
         insert into virtual_machines (id, vmid, subnet_id, boot_storage_class_id,
             vcpu, memory_mib, boot_disk_gib, mac_address, login_user, private_ip)
         select ids.id, 30000 + ids.n, $2, (select id from storage_classes limit 1),
             1, 256, 1, ('02:00:00:00:01:' || lpad(to_hex(ids.n), 2, '0'))::macaddr,
             'root', ('10.10.40.' || ids.n)::inet
         from ids join resources_inserted r on r.id = ids.id
         join vmids_inserted v on v.vmid = 30000 + ids.n",
    )
    .bind(project)
    .bind(subnet)
    .execute(server.pool())
    .await
    .unwrap();
    let mut second = first.clone();
    second["source_vmid"] = json!(9002);
    second["name"] = json!("adopted-two");
    let (a, b) = tokio::join!(server.start(first), server.start(second));
    let (winner, loser) = if a.0 == StatusCode::ACCEPTED {
        (a, b)
    } else {
        (b, a)
    };
    assert_eq!(winner.0, StatusCode::ACCEPTED, "{:?}", winner.1);
    assert_eq!(loser.0, StatusCode::CONFLICT, "{:?}", loser.1);
    assert_eq!(
        loser.1["error"],
        "destination subnet has no free private addresses"
    );
    let counts: (i64, i64, i64, i64, i64) = sqlx::query_as(
        "select (select count(*) from adoptions), (select count(*) from jobs),
         (select count(*) from operations), (select count(*) from vmids),
         (select count(*) from virtual_machines where private_ip is not null)",
    )
    .fetch_one(server.pool())
    .await
    .unwrap();
    assert_eq!(counts, (1, 1, 1, 252, 252));
    let ip: String = sqlx::query_scalar("select host(v.private_ip) from adoptions a join virtual_machines v on v.id = a.vm_id where a.id = $1")
        .bind(uuid(&winner.1, "adoption_id")).fetch_one(server.pool()).await.unwrap();
    assert_eq!(ip, "10.10.40.254");
}

#[tokio::test]
async fn refuses_missing_or_unverified_admission_inputs() {
    let Some(server) = Server::new(true, true).await else {
        return;
    };
    let body = server.fixture().await;
    for (field, value, status) in [
        ("source_vmid", json!(99), StatusCode::BAD_REQUEST),
        ("source_vmid", json!(9003), StatusCode::NOT_FOUND),
        ("project_id", json!(Uuid::now_v7()), StatusCode::NOT_FOUND),
        ("subnet_id", json!(Uuid::now_v7()), StatusCode::NOT_FOUND),
    ] {
        let mut input = body.clone();
        input[field] = value;
        assert_eq!(server.start(input).await.0, status);
    }
    server
        .reader
        .anonymous_source
        .store(true, Ordering::Relaxed);
    assert_eq!(server.start(body.clone()).await.0, StatusCode::CONFLICT);
    server
        .reader
        .anonymous_source
        .store(false, Ordering::Relaxed);
    sqlx::query("insert into project_quotas (project_id, max_vcpu) values ($1, 3)")
        .bind(uuid(&body, "project_id"))
        .execute(server.pool())
        .await
        .unwrap();
    let (status, rejected) = server.start(body).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        rejected["error"],
        "the project has insufficient Virtual Machine quota"
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("select (select count(*) from vmids) + (select count(*) from adoptions) + (select count(*) from jobs)")
            .fetch_one(server.pool())
            .await
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn serializes_opposite_decisions_and_replays_the_winner_without_requeueing() {
    let Some(server) = Server::new(true, true).await else {
        return;
    };
    let (status, accepted) = server.start(server.fixture().await).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    let adoption = uuid(&accepted, "adoption_id");
    server.prepare(adoption).await;
    let mut tx = server.pool().begin().await.unwrap();
    sqlx::query("select id from adoptions where id = $1 for update")
        .bind(adoption)
        .execute(&mut *tx)
        .await
        .unwrap();
    let (confirm, rollback, _) = tokio::join!(
        server.decide(adoption, Decision::Confirm),
        server.decide(adoption, Decision::Rollback),
        async {
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                loop {
                    let waiting: i64 = sqlx::query_scalar(
                        "select count(*) from pg_stat_activity
                         where datname = current_database() and wait_event_type = 'Lock'",
                    )
                    .fetch_one(server.pool())
                    .await
                    .unwrap();
                    if waiting == 2 {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("both decisions wait for the adoption row");
            tx.commit().await.unwrap();
        },
    );
    let (decision, winner, loser) = if confirm.0 == StatusCode::ACCEPTED {
        (Decision::Confirm, confirm, rollback)
    } else {
        (Decision::Rollback, rollback, confirm)
    };
    assert_eq!(winner.0, StatusCode::ACCEPTED, "{:?}", winner.1);
    assert_eq!(loser.0, StatusCode::CONFLICT, "{:?}", loser.1);
    let operation = uuid(&winner.1, "operation_id");
    let jobs: Vec<Uuid> = sqlx::query_scalar("select operation_id from jobs")
        .fetch_all(server.pool())
        .await
        .unwrap();
    assert_eq!(jobs, [operation]);
    sqlx::query("delete from jobs")
        .execute(server.pool())
        .await
        .unwrap();
    server.reader.offline.store(true, Ordering::Relaxed);
    assert_eq!(server.decide(adoption, decision).await, winner);
    let counts: (i64, i64) =
        sqlx::query_as("select (select count(*) from jobs), (select count(*) from operations)")
            .fetch_one(server.pool())
            .await
            .unwrap();
    assert_eq!(counts, (0, 2));
}

#[tokio::test]
async fn rollback_receipt_survives_removal_of_the_copy() {
    let Some(server) = Server::new(true, true).await else {
        return;
    };
    let (status, accepted) = server.start(server.fixture().await).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    let adoption = uuid(&accepted, "adoption_id");
    let first = server.decide(adoption, Decision::Rollback).await;
    assert_eq!(first.0, StatusCode::ACCEPTED, "{:?}", first.1);
    let mut tx = server.pool().begin().await.unwrap();
    sqlx::query("delete from resources where id = (select vm_id from adoptions where id = $1)")
        .bind(adoption)
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("update adoptions set status = 'rolled_back' where id = $1")
        .bind(adoption)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(server.decide(adoption, Decision::Rollback).await, first);
}
