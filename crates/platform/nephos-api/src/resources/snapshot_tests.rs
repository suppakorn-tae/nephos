//! Tests for the snapshot routes: a member takes, lists, deletes and rolls
//! back snapshots of a Virtual Machine; a roll back of a running VM says it
//! was stopped first; non-members and unknown VMs get 404 without Proxmox
//! being asked; provider failures are sanitized. They go through the real
//! router, a fresh database and a fake snapshot provider, and return early
//! when no test PostgreSQL is reachable.

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use nephos_store::{
    Database, TestDatabase,
    users::{self, NewSession, NewUser},
};
use pve_client::GuardViolation;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use time::{Duration, OffsetDateTime};
use tower::ServiceExt as _;
use uuid::Uuid;

use super::*;

/// What the fake provider answers with.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Outcome {
    /// Proxmox finishes the operation.
    #[default]
    Ok,
    /// The isolation guard refused: the VM left the Nephos pool.
    GuardViolation,
    /// Proxmox answered 404: the VM or snapshot is gone.
    NotFound,
    /// Proxmox could not be reached at all (a transport failure).
    Unreachable,
    /// The Proxmox task did not finish in time.
    Timeout,
    /// Proxmox answered 500 with internals that must not leak.
    ProxmoxError,
}

/// Makes project names unique within the process (each test gets its own
/// database, but one test may create several projects).
static PROJECT_SEQ: AtomicU64 = AtomicU64::new(0);

/// A fake snapshot provider: records every call and answers with the canned
/// outcome or an injected failure.
#[derive(Default)]
struct FakeSnapshots {
    calls: Mutex<Vec<String>>,
    outcome: Mutex<Outcome>,
    /// What a roll back reports: whether the VM was running (stopped first).
    rollback_stopped: AtomicBool,
}

impl FakeSnapshots {
    fn recorded(&self) -> Vec<String> {
        self.calls.lock().expect("calls").clone()
    }

    fn set_outcome(&self, outcome: Outcome) {
        *self.outcome.lock().expect("outcome") = outcome;
    }

    fn set_rollback_stopped(&self, stopped: bool) {
        self.rollback_stopped.store(stopped, Ordering::Relaxed);
    }

    fn record(&self, call: String) {
        self.calls.lock().expect("calls").push(call);
    }

    fn outcome(&self) -> Outcome {
        // The outcome is copied out before any await: the future must be
        // `Send`, and a `MutexGuard` is not.
        *self.outcome.lock().expect("outcome")
    }

    /// The injected failure for the current outcome, `None` when Proxmox
    /// answers. The unreachable case builds a real transport failure: a
    /// client at a dead port cannot be faked by hand.
    async fn failure(&self, vmid: u32) -> Option<nephos_prov_vm::Error> {
        match self.outcome() {
            Outcome::Ok => None,
            Outcome::GuardViolation => Some(nephos_prov_vm::Error::Pve(pve_client::Error::Guard(
                GuardViolation::NotInPool {
                    vmid,
                    pool: "nephos".to_owned(),
                },
            ))),
            Outcome::NotFound => Some(nephos_prov_vm::Error::Pve(pve_client::Error::Api {
                status: 404,
                message: "no such snapshot".to_owned(),
            })),
            Outcome::Timeout => Some(nephos_prov_vm::Error::Pve(pve_client::Error::TaskTimeout {
                upid: "UPID:node-1:0000000A:0000000B:6750A1B3:qmsnapshot:10001:nephos@pve!panel:"
                    .to_owned(),
                secs: 60,
            })),
            Outcome::ProxmoxError => Some(nephos_prov_vm::Error::Pve(pve_client::Error::Api {
                status: 500,
                message: "internal detail: token-secret-xyz".to_owned(),
            })),
            Outcome::Unreachable => {
                let config =
                    pve_client::Config::new("http://127.0.0.1:1", "nephos@pve!test", "test-secret")
                        .expect("config");
                let client = pve_client::PveClient::new(config).expect("client");
                Some(
                    client
                        .list_snapshots(vmid)
                        .await
                        .expect_err("dead port")
                        .into(),
                )
            }
        }
    }
}

#[async_trait::async_trait]
impl nephos_prov_vm::VmSnapshots for FakeSnapshots {
    async fn create_snapshot(
        &self,
        vmid: u32,
        spec: &nephos_prov_vm::SnapshotSpec,
    ) -> nephos_prov_vm::Result<()> {
        self.record(format!(
            "create {vmid} {} vmstate={:?} description={:?}",
            spec.name, spec.vmstate, spec.description
        ));
        match self.failure(vmid).await {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    async fn delete_snapshot(&self, vmid: u32, name: &str) -> nephos_prov_vm::Result<bool> {
        self.record(format!("delete {vmid} {name}"));
        match self.failure(vmid).await {
            Some(error) => Err(error),
            None => Ok(true),
        }
    }

    async fn rollback_snapshot(
        &self,
        vmid: u32,
        name: &str,
    ) -> nephos_prov_vm::Result<nephos_prov_vm::RollbackOutcome> {
        self.record(format!("rollback {vmid} {name}"));
        match self.failure(vmid).await {
            Some(error) => Err(error),
            None => Ok(nephos_prov_vm::RollbackOutcome {
                stopped_first: self.rollback_stopped.load(Ordering::Relaxed),
            }),
        }
    }
}

struct TestServer {
    state: AppState,
    provider: Arc<FakeSnapshots>,
    _database: TestDatabase,
}

impl TestServer {
    async fn start() -> Option<Self> {
        let database = TestDatabase::new().await.ok()?;
        let db = Database::connect(database.url()).await.ok()?;
        let provider = Arc::new(FakeSnapshots::default());
        let state = AppState::new(db).with_vm_snapshots(provider.clone());
        Some(Self {
            state,
            provider,
            _database: database,
        })
    }

    fn app(&self) -> Router {
        crate::router(self.state.clone())
    }

    fn pool(&self) -> &sqlx::PgPool {
        self.state.db().pool()
    }

    /// A signed-in user and their session token.
    async fn user(&self, username: &str, admin: bool) -> (Uuid, String) {
        let user = users::create(
            self.pool(),
            None,
            &NewUser {
                username: username.to_owned(),
                first_name: "Test".to_owned(),
                last_name: "Person".to_owned(),
                email: None,
                is_admin: admin,
                password_hash: None,
                must_change: false,
            },
        )
        .await
        .expect("user");
        let token = format!("snapshot-{username}-session");
        users::create_session(
            self.pool(),
            &NewSession {
                token_hash: &Sha256::digest(token.as_bytes()),
                user_id: user.id,
                source_ip: None,
                user_agent: None,
                expires_at: OffsetDateTime::now_utc() + Duration::hours(1),
            },
            "password",
            None,
        )
        .await
        .expect("session");
        (user.id, token)
    }

    /// A project with the given members; names are unique per database.
    async fn project(&self, members: &[(Uuid, &str)]) -> Uuid {
        let id = Uuid::now_v7();
        sqlx::query("insert into projects (id, name) values ($1, $2)")
            .bind(id)
            .bind(format!(
                "demo-{}",
                PROJECT_SEQ.fetch_add(1, Ordering::Relaxed)
            ))
            .execute(self.pool())
            .await
            .expect("project");
        for (user, role) in members {
            sqlx::query(
                "insert into project_members (project_id, user_id, role) \
                 values ($1, $2, $3::project_role)",
            )
            .bind(id)
            .bind(user)
            .bind(role)
            .execute(self.pool())
            .await
            .expect("member");
        }
        id
    }

    /// A Virtual Machine row; its other references are not the point here,
    /// so they are not enforced (the guest tests' pattern).
    async fn vm(&self, project: Uuid, vmid: i32) -> Uuid {
        let id = Uuid::now_v7();
        let mut tx = self.pool().begin().await.expect("tx");
        sqlx::query("set local session_replication_role = replica")
            .execute(&mut *tx)
            .await
            .expect("relax");
        sqlx::query("insert into resources (id, project_id, kind, name) values ($1, $2, 'vm', $3)")
            .bind(id)
            .bind(project)
            .bind(format!("vm-{vmid}"))
            .execute(&mut *tx)
            .await
            .expect("resource");
        sqlx::query(
            "insert into virtual_machines (id, vmid, subnet_id, image_build_id, vcpu, \
             memory_mib, boot_disk_gib, boot_storage_class_id, mac_address, login_user, \
             power_state, serial_console) \
             values ($1, $2, uuidv7(), uuidv7(), 1, 512, 10, uuidv7(), \
             ('02:00:00:00:00:' || lpad(to_hex($2 % 256), 2, '0'))::macaddr, 'ubuntu', \
             'running'::vm_power_state, true)",
        )
        .bind(id)
        .bind(vmid)
        .execute(&mut *tx)
        .await
        .expect("vm");
        tx.commit().await.expect("commit");
        id
    }

    async fn send(
        &self,
        method: Method,
        path: &str,
        token: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut builder = Request::builder().method(method).uri(path);
        if let Some(token) = token {
            builder = builder.header(header::COOKIE, format!("__Host-nephos={token}"));
        }
        let request = match body {
            Some(body) => builder
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_vec(&body).expect("body json")))
                .expect("request"),
            None => builder.body(Body::empty()).expect("request"),
        };
        let response = self.app().oneshot(request).await.expect("response");
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 64 * 1024)
            .await
            .expect("body");
        let body = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
        (status, body)
    }

    async fn get(&self, path: &str, token: Option<&str>) -> (StatusCode, Value) {
        self.send(Method::GET, path, token, None).await
    }

    async fn post(&self, path: &str, token: Option<&str>, body: Value) -> (StatusCode, Value) {
        self.send(Method::POST, path, token, Some(body)).await
    }

    async fn delete(&self, path: &str, token: Option<&str>) -> (StatusCode, Value) {
        self.send(Method::DELETE, path, token, None).await
    }

    fn list_path(project: Uuid, vm: Uuid) -> String {
        format!("/api/projects/{project}/vm/{vm}/snapshots")
    }

    fn snapshot_path(project: Uuid, vm: Uuid, snapshot: Uuid) -> String {
        format!("/api/projects/{project}/vm/{vm}/snapshots/{snapshot}")
    }

    fn rollback_path(project: Uuid, vm: Uuid, snapshot: Uuid) -> String {
        format!("{}/rollback", Self::snapshot_path(project, vm, snapshot))
    }

    /// Takes a snapshot through the route and returns its id.
    async fn take(&self, project: Uuid, vm: Uuid, token: &str, name: &str) -> Uuid {
        let (status, body) = self
            .post(
                &Self::list_path(project, vm),
                Some(token),
                json!({"name": name}),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        body["id"].as_str().expect("id").parse().expect("uuid")
    }
}

#[tokio::test]
async fn a_member_takes_a_snapshot_and_sees_it_in_the_list() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (member, token) = server.user("member", false).await;
    let project = server.project(&[(member, "member")]).await;
    let vm = server.vm(project, 10_101).await;

    let (status, body) = server
        .post(
            &TestServer::list_path(project, vm),
            Some(&token),
            json!({"name": "before-upgrade", "vmstate": true, "description": "a clean state"}),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["name"], json!("before-upgrade"));
    assert_eq!(body["vm"], json!(vm.to_string()));
    assert_eq!(body["description"], json!("a clean state"));
    let created_id = body["id"].as_str().expect("id").to_owned();
    // The provider got the VMID, the name and the RAM flag.
    assert_eq!(
        server.provider.recorded(),
        vec!["create 10101 before-upgrade vmstate=Some(true) description=Some(\"a clean state\")"]
    );
    // The row is in the database, with the taker recorded.
    let row: (String, Option<String>) =
        sqlx::query_as("select pve_name, description from snapshots where vm_id = $1")
            .bind(vm)
            .fetch_one(server.pool())
            .await
            .expect("row");
    assert_eq!(row.0, "before-upgrade");
    assert_eq!(row.1.as_deref(), Some("a clean state"));

    let (status, body) = server
        .get(&TestServer::list_path(project, vm), Some(&token))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let snapshots = body.as_array().expect("array");
    assert_eq!(snapshots.len(), 1);
    assert_eq!(snapshots[0]["name"], json!("before-upgrade"));
    assert_eq!(snapshots[0]["id"], json!(created_id));
}

#[tokio::test]
async fn taking_the_same_name_twice_is_a_conflict() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (member, token) = server.user("member", false).await;
    let project = server.project(&[(member, "member")]).await;
    let vm = server.vm(project, 10_102).await;
    let path = TestServer::list_path(project, vm);

    server.take(project, vm, &token, "before-upgrade").await;
    let (status, body) = server
        .post(&path, Some(&token), json!({"name": "before-upgrade"}))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    // The provider was asked exactly once.
    assert_eq!(server.provider.recorded().len(), 1);
}

#[tokio::test]
async fn an_invalid_snapshot_name_is_refused() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (member, token) = server.user("member", false).await;
    let project = server.project(&[(member, "member")]).await;
    let vm = server.vm(project, 10_103).await;
    let path = TestServer::list_path(project, vm);

    for name in ["1starts-with-a-digit", "has space", "x", &"a".repeat(41)] {
        let (status, body) = server
            .post(&path, Some(&token), json!({"name": name}))
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{name}: {body}");
    }
    assert!(server.provider.recorded().is_empty());
}

#[tokio::test]
async fn a_member_deletes_a_snapshot() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (member, token) = server.user("member", false).await;
    let project = server.project(&[(member, "member")]).await;
    let vm = server.vm(project, 10_104).await;
    let snapshot = server.take(project, vm, &token, "before-upgrade").await;

    let (status, _) = server
        .delete(
            &TestServer::snapshot_path(project, vm, snapshot),
            Some(&token),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(
        server
            .provider
            .recorded()
            .contains(&"delete 10104 before-upgrade".to_owned())
    );
    // The row is gone: the list is empty and a second delete is a 404.
    let (status, body) = server
        .get(&TestServer::list_path(project, vm), Some(&token))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body.as_array().map(Vec::len), Some(0));
    let (status, _) = server
        .delete(
            &TestServer::snapshot_path(project, vm, snapshot),
            Some(&token),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn rolling_back_a_running_vm_stops_it_first_and_says_so() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (member, token) = server.user("member", false).await;
    let project = server.project(&[(member, "member")]).await;
    let vm = server.vm(project, 10_105).await;
    let snapshot = server.take(project, vm, &token, "before-upgrade").await;
    // The provider reports the VM was running: it stopped it first.
    server.provider.set_rollback_stopped(true);

    let (status, body) = server
        .post(
            &TestServer::rollback_path(project, vm, snapshot),
            Some(&token),
            json!({}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["stopped_first"], json!(true));
    assert_eq!(
        body["message"],
        json!("The Virtual Machine was running; it was stopped before the roll back.")
    );
    assert!(
        server
            .provider
            .recorded()
            .contains(&"rollback 10105 before-upgrade".to_owned())
    );
    // The snapshot survives the roll back: it is still listed.
    let (status, body) = server
        .get(&TestServer::list_path(project, vm), Some(&token))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body.as_array().map(Vec::len), Some(1));
}

#[tokio::test]
async fn rolling_back_a_stopped_vm_reports_no_stop() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (member, token) = server.user("member", false).await;
    let project = server.project(&[(member, "member")]).await;
    let vm = server.vm(project, 10_106).await;
    let snapshot = server.take(project, vm, &token, "before-upgrade").await;

    let (status, body) = server
        .post(
            &TestServer::rollback_path(project, vm, snapshot),
            Some(&token),
            json!({}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["stopped_first"], json!(false));
    assert_eq!(
        body["message"],
        json!("The Virtual Machine was rolled back to the snapshot.")
    );
}

#[tokio::test]
async fn viewers_cannot_take_delete_or_roll_back() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (member, member_token) = server.user("member", false).await;
    let (viewer, viewer_token) = server.user("viewer", false).await;
    let project = server
        .project(&[(member, "member"), (viewer, "viewer")])
        .await;
    let vm = server.vm(project, 10_107).await;
    let snapshot = server
        .take(project, vm, &member_token, "before-upgrade")
        .await;

    let (status, _) = server
        .post(
            &TestServer::list_path(project, vm),
            Some(&viewer_token),
            json!({"name": "another-one"}),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = server
        .delete(
            &TestServer::snapshot_path(project, vm, snapshot),
            Some(&viewer_token),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = server
        .post(
            &TestServer::rollback_path(project, vm, snapshot),
            Some(&viewer_token),
            json!({}),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    // Only the member's take reached the provider.
    assert_eq!(server.provider.recorded().len(), 1);
}

#[tokio::test]
async fn a_non_member_gets_404_and_proxmox_is_not_asked() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (member, token) = server.user("member", false).await;
    let (_outsider, outsider_token) = server.user("outsider", false).await;
    let project = server.project(&[(member, "member")]).await;
    let vm = server.vm(project, 10_108).await;

    let (status, _) = server
        .post(
            &TestServer::list_path(project, vm),
            Some(&outsider_token),
            json!({"name": "before-upgrade"}),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = server
        .get(&TestServer::list_path(project, vm), Some(&outsider_token))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(server.provider.recorded().is_empty());
    // A member of one project asking for another project's Virtual Machine
    // gets the same 404.
    let other = server.project(&[(member, "member")]).await;
    let (status, _) = server
        .get(&TestServer::list_path(other, vm), Some(&token))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn an_unknown_snapshot_is_404() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (member, token) = server.user("member", false).await;
    let project = server.project(&[(member, "member")]).await;
    let vm = server.vm(project, 10_109).await;
    let missing = Uuid::now_v7();

    let (status, _) = server
        .delete(
            &TestServer::snapshot_path(project, vm, missing),
            Some(&token),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = server
        .post(
            &TestServer::rollback_path(project, vm, missing),
            Some(&token),
            json!({}),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(server.provider.recorded().is_empty());
}

#[tokio::test]
async fn a_proxmox_failure_is_sanitized_and_leaves_no_row() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (member, token) = server.user("member", false).await;
    let project = server.project(&[(member, "member")]).await;
    let vm = server.vm(project, 10_110).await;
    let path = TestServer::list_path(project, vm);
    server.provider.set_outcome(Outcome::ProxmoxError);

    let (status, body) = server
        .post(&path, Some(&token), json!({"name": "before-upgrade"}))
        .await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
    // The Proxmox internals never leave the server.
    assert!(!body.to_string().contains("token-secret-xyz"), "{body}");
    // The failed take left no row, so a retry with a working Proxmox is clean.
    let rows: i64 = sqlx::query_scalar("select count(*) from snapshots where vm_id = $1")
        .bind(vm)
        .fetch_one(server.pool())
        .await
        .expect("count");
    assert_eq!(rows, 0);
    server.provider.set_outcome(Outcome::Ok);
    let (status, _) = server
        .post(&path, Some(&token), json!({"name": "before-upgrade"}))
        .await;
    assert_eq!(status, StatusCode::CREATED);
}

#[tokio::test]
async fn guard_refusals_are_404_and_unreachable_proxmox_is_503() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (member, token) = server.user("member", false).await;
    let project = server.project(&[(member, "member")]).await;
    let vm = server.vm(project, 10_111).await;
    let snapshot = server.take(project, vm, &token, "before-upgrade").await;
    let path = TestServer::list_path(project, vm);

    // The guard refused: the VM left the Nephos pool (ISO-01/02).
    server.provider.set_outcome(Outcome::GuardViolation);
    let (status, _) = server
        .delete(
            &TestServer::snapshot_path(project, vm, snapshot),
            Some(&token),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Proxmox no longer knows the VM: the same 404.
    server.provider.set_outcome(Outcome::NotFound);
    let (status, _) = server
        .post(
            &TestServer::rollback_path(project, vm, snapshot),
            Some(&token),
            json!({}),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    server.provider.set_outcome(Outcome::Unreachable);
    let (status, body) = server
        .post(&path, Some(&token), json!({"name": "another-one"}))
        .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");

    server.provider.set_outcome(Outcome::Timeout);
    let (status, body) = server
        .post(
            &TestServer::rollback_path(project, vm, snapshot),
            Some(&token),
            json!({}),
        )
        .await;
    assert_eq!(status, StatusCode::GATEWAY_TIMEOUT, "{body}");
}
