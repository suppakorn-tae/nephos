//! Tests for the VM guest agent info route: members read filesystems,
//! addresses and the OS while the agent runs; an agent that does not answer
//! is a clear `not-running` state, not an error; non-members and unknown VMs
//! get 404 without Proxmox being asked. They go through the real router and
//! a fresh database, and return early when no test PostgreSQL is reachable.

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use nephos_store::{
    Database, TestDatabase,
    users::{self, NewSession, NewUser},
};
use pve_client::GuardViolation;
use serde_json::Value;
use sha2::{Digest, Sha256};
use time::{Duration, OffsetDateTime};
use tower::ServiceExt as _;
use uuid::Uuid;

use super::*;

/// What the fake source answers with.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Outcome {
    /// The agent answers: the canned filesystems, interfaces and OS.
    #[default]
    Ok,
    /// The agent did not answer: Proxmox reports the agent command failed.
    AgentNotRunning,
    /// The isolation guard refused: the VM left the Nephos pool.
    GuardViolation,
    /// Proxmox answered 404: the VM is gone.
    NotFound,
    /// Proxmox could not be reached at all (a transport failure).
    Unreachable,
    /// The agent pings, but a data read fails with internals that must not
    /// leak.
    DataError,
}

/// Makes project names unique within the process (each test gets its own
/// database, but one test may create several projects).
static PROJECT_SEQ: AtomicU64 = AtomicU64::new(0);

/// A real client pointed at a loopback port nothing listens on: its calls
/// fail at the connection level, which is how "Proxmox unreachable" reaches
/// the route (the client's own `reqwest::Error` cannot be built by hand).
fn unreachable_client() -> pve_client::PveClient {
    let config = pve_client::Config::new("http://127.0.0.1:1", "nephos@pve!test", "test-secret")
        .expect("config");
    pve_client::PveClient::new(config).expect("client")
}

/// A fake guest agent source: records every call (method and VMID) and
/// answers with the canned data or an injected failure.
#[derive(Default)]
struct FakeSource {
    calls: Mutex<Vec<(String, u32)>>,
    outcome: Mutex<Outcome>,
}

impl FakeSource {
    fn recorded(&self) -> Vec<(String, u32)> {
        self.calls.lock().expect("calls").clone()
    }

    fn set_outcome(&self, outcome: Outcome) {
        *self.outcome.lock().expect("outcome") = outcome;
    }

    fn record(&self, method: &str, vmid: u32) {
        self.calls
            .lock()
            .expect("calls")
            .push((method.to_owned(), vmid));
    }
}

#[async_trait::async_trait]
impl VmGuestSource for FakeSource {
    async fn agent_ping(&self, vmid: u32) -> pve_client::Result<()> {
        self.record("ping", vmid);
        // The outcome is copied out before any await: the future must be
        // `Send`, and a `MutexGuard` is not.
        let outcome = *self.outcome.lock().expect("outcome");
        match outcome {
            Outcome::Ok | Outcome::DataError => Ok(()),
            Outcome::AgentNotRunning => Err(pve_client::Error::Api {
                status: 400,
                message: "Guest agent is not running".to_owned(),
            }),
            Outcome::GuardViolation => Err(pve_client::Error::Guard(GuardViolation::NotInPool {
                vmid,
                pool: "nephos".to_owned(),
            })),
            Outcome::NotFound => Err(pve_client::Error::Api {
                status: 404,
                message: "no such file".to_owned(),
            }),
            Outcome::Unreachable => Err(unreachable_client()
                .agent_ping(vmid)
                .await
                .expect_err("dead port")),
        }
    }

    async fn agent_filesystems(
        &self,
        vmid: u32,
    ) -> pve_client::Result<Vec<pve_client::AgentFilesystem>> {
        self.record("filesystems", vmid);
        match *self.outcome.lock().expect("outcome") {
            Outcome::DataError => Err(pve_client::Error::Api {
                status: 500,
                message: "internal detail: token-secret-xyz".to_owned(),
            }),
            _ => Ok(canned_filesystems()),
        }
    }

    async fn agent_interfaces(
        &self,
        vmid: u32,
    ) -> pve_client::Result<Vec<pve_client::AgentInterface>> {
        self.record("interfaces", vmid);
        Ok(canned_interfaces())
    }

    async fn agent_os_info(&self, vmid: u32) -> pve_client::Result<pve_client::AgentOsInfo> {
        self.record("osinfo", vmid);
        Ok(canned_os_info())
    }
}

/// The filesystems every successful read answers with: one full entry and
/// one the agent reported no sizes for.
fn canned_filesystems() -> Vec<pve_client::AgentFilesystem> {
    vec![
        pve_client::AgentFilesystem {
            name: "/dev/sda1".to_owned(),
            mountpoint: "/".to_owned(),
            fs_type: "ext4".to_owned(),
            total_bytes: Some(10_737_418_240),
            used_bytes: Some(5_368_709_120),
        },
        pve_client::AgentFilesystem {
            name: "/dev/tmpfs".to_owned(),
            mountpoint: "/tmp".to_owned(),
            fs_type: "tmpfs".to_owned(),
            total_bytes: None,
            used_bytes: None,
        },
    ]
}

/// The interfaces every successful read answers with: one with an IPv4 and
/// an IPv6 address.
fn canned_interfaces() -> Vec<pve_client::AgentInterface> {
    vec![pve_client::AgentInterface {
        name: "eth0".to_owned(),
        hardware_address: Some("02:00:00:00:10:01".to_owned()),
        ip_addresses: vec![
            pve_client::AgentIpAddress {
                address: "10.10.40.11".to_owned(),
                kind: "ipv4".to_owned(),
                prefix: Some(24),
            },
            pve_client::AgentIpAddress {
                address: "fe80::20:1ff:fe00:1".to_owned(),
                kind: "ipv6".to_owned(),
                prefix: Some(64),
            },
        ],
    }]
}

/// The OS every successful read answers with.
fn canned_os_info() -> pve_client::AgentOsInfo {
    pve_client::AgentOsInfo {
        id: Some("ubuntu".to_owned()),
        name: Some("Ubuntu".to_owned()),
        pretty_name: Some("Ubuntu 24.04.1 LTS".to_owned()),
        version: Some("24.04.1 LTS (Noble Numbat)".to_owned()),
        kernel_release: Some("6.8.0-45-generic".to_owned()),
        machine: Some("x86_64".to_owned()),
    }
}

struct TestServer {
    state: AppState,
    source: Arc<FakeSource>,
    _database: TestDatabase,
}

impl TestServer {
    async fn start() -> Option<Self> {
        let database = TestDatabase::new().await.ok()?;
        let db = Database::connect(database.url()).await.ok()?;
        let source = Arc::new(FakeSource::default());
        let state = AppState::new(db).with_vm_guest(source.clone());
        Some(Self {
            state,
            source,
            _database: database,
        })
    }

    fn app(&self) -> Router {
        crate::router(self.state.clone())
    }

    fn pool(&self) -> &sqlx::PgPool {
        self.state.db().pool()
    }

    /// A signed-in user and their session token. The session row is created
    /// directly; the token is unique per user because `sessions` keys on the
    /// token's SHA-256.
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
        let token = format!("vm-guest-{username}-session");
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

    /// A project with the given members; a memberless project answers 404 to
    /// everyone but an administrator. Names are unique per database.
    async fn project(&self, members: &[(Uuid, &str)]) -> Uuid {
        let id = Uuid::now_v7();
        sqlx::query("insert into projects (id, name) values ($1, $2)")
            .bind(id)
            // Project names are 1-30 lower-case alphanumeric/dash chars.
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
    /// so they are not enforced (the metrics tests' pattern).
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

    async fn get(&self, path: &str, token: Option<&str>) -> (StatusCode, Value) {
        let mut builder = Request::builder().uri(path);
        if let Some(token) = token {
            builder = builder.header(header::COOKIE, format!("__Host-nephos={token}"));
        }
        let response = self
            .app()
            .oneshot(builder.body(Body::empty()).expect("request"))
            .await
            .expect("response");
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 64 * 1024)
            .await
            .expect("body");
        // A routing rejection (malformed path id) may answer without a JSON
        // body; keep whatever came back so the status stays assertable.
        let body = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
        (status, body)
    }

    fn guest_path(project: Uuid, vm: Uuid) -> String {
        format!("/api/projects/{project}/vm/{vm}/guest")
    }
}

#[tokio::test]
async fn a_member_reads_the_guest_agent_info() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (member, token) = server.user("member", false).await;
    let (viewer, viewer_token) = server.user("viewer", false).await;
    let project = server
        .project(&[(member, "member"), (viewer, "viewer")])
        .await;
    let vm = server.vm(project, 10_101).await;
    let path = TestServer::guest_path(project, vm);

    let (status, body) = server.get(&path, Some(&token)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["vm"], serde_json::json!(vm.to_string()));
    assert_eq!(body["vmid"], serde_json::json!(10_101));
    assert_eq!(body["agent"], serde_json::json!("running"));
    // The filesystems with their usage.
    assert_eq!(body["filesystems"].as_array().map(Vec::len), Some(2));
    assert_eq!(
        body["filesystems"][0]["name"],
        serde_json::json!("/dev/sda1")
    );
    assert_eq!(body["filesystems"][0]["mountpoint"], serde_json::json!("/"));
    assert_eq!(body["filesystems"][0]["fs_type"], serde_json::json!("ext4"));
    assert_eq!(
        body["filesystems"][0]["total_bytes"],
        serde_json::json!(10_737_418_240u64)
    );
    assert_eq!(
        body["filesystems"][0]["used_bytes"],
        serde_json::json!(5_368_709_120u64)
    );
    assert!(body["filesystems"][1]["total_bytes"].is_null());
    // The IP addresses on the interfaces.
    assert_eq!(body["interfaces"].as_array().map(Vec::len), Some(1));
    assert_eq!(body["interfaces"][0]["name"], serde_json::json!("eth0"));
    assert_eq!(
        body["interfaces"][0]["ip_addresses"][0]["address"],
        serde_json::json!("10.10.40.11")
    );
    assert_eq!(
        body["interfaces"][0]["ip_addresses"][0]["kind"],
        serde_json::json!("ipv4")
    );
    assert_eq!(
        body["interfaces"][0]["ip_addresses"][0]["prefix"],
        serde_json::json!(24)
    );
    assert_eq!(
        body["interfaces"][0]["ip_addresses"][1]["kind"],
        serde_json::json!("ipv6")
    );
    // The OS.
    assert_eq!(body["os"]["id"], serde_json::json!("ubuntu"));
    assert_eq!(
        body["os"]["pretty_name"],
        serde_json::json!("Ubuntu 24.04.1 LTS")
    );
    assert_eq!(body["os"]["machine"], serde_json::json!("x86_64"));
    // The source was pinged first, then the three reads, all for this VM.
    assert_eq!(
        server.source.recorded(),
        [
            ("ping".to_owned(), 10_101),
            ("filesystems".to_owned(), 10_101),
            ("interfaces".to_owned(), 10_101),
            ("osinfo".to_owned(), 10_101),
        ]
    );

    // A Viewer is read-only but may read the info.
    let (status, _) = server.get(&path, Some(&viewer_token)).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn agent_not_running_is_a_clear_state_not_an_error() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (member, token) = server.user("member", false).await;
    let project = server.project(&[(member, "member")]).await;
    let vm = server.vm(project, 10_102).await;
    let path = TestServer::guest_path(project, vm);

    // The agent does not answer: a 200 with `agent: "not-running"`, empty
    // data and a null OS — a clear state, not a 5xx error.
    server.source.set_outcome(Outcome::AgentNotRunning);
    let (status, body) = server.get(&path, Some(&token)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["agent"], serde_json::json!("not-running"));
    assert_eq!(body["filesystems"], serde_json::json!([]));
    assert_eq!(body["interfaces"], serde_json::json!([]));
    assert!(body["os"].is_null());
    // Only the ping was made: no data read was attempted after it failed.
    assert_eq!(server.source.recorded(), [("ping".to_owned(), 10_102)]);
}

#[tokio::test]
async fn non_members_and_unknown_vms_get_404_without_asking_proxmox() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (member, token) = server.user("member", false).await;
    let (_, stranger_token) = server.user("stranger", false).await;
    let project = server.project(&[(member, "member")]).await;
    let other = server.project(&[]).await;
    let vm = server.vm(project, 10_103).await;
    let foreign = server.vm(other, 10_104).await;

    // Not a member: the same 404 as everything else.
    let (status, body) = server
        .get(&TestServer::guest_path(project, vm), Some(&stranger_token))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(body["error"].as_str().is_some());
    // A member asking about a VM another project owns: also 404.
    let (status, _) = server
        .get(&TestServer::guest_path(project, foreign), Some(&token))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // An unknown VM id in a project the caller belongs to: 404.
    let (status, _) = server
        .get(
            &TestServer::guest_path(project, Uuid::now_v7()),
            Some(&token),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // A malformed VM id never reaches the handler (a routing rejection).
    let (status, _) = server
        .get(
            &format!("/api/projects/{project}/vm/not-a-uuid/guest"),
            Some(&token),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    // None of the refusals above asked Proxmox for anything.
    assert!(server.source.recorded().is_empty());
    // The member's own VM works, proving the 404s were scoping.
    let (status, _) = server
        .get(&TestServer::guest_path(project, vm), Some(&token))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(server.source.recorded().len(), 4);
}

#[tokio::test]
async fn proxmox_failures_map_to_clean_answers() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (member, token) = server.user("member", false).await;
    let project = server.project(&[(member, "member")]).await;
    let vm = server.vm(project, 10_105).await;
    let path = TestServer::guest_path(project, vm);

    // The guard refused (the VM left the pool) and Proxmox answered 404:
    // both are the same 404 as an unknown VM.
    for outcome in [Outcome::GuardViolation, Outcome::NotFound] {
        server.source.set_outcome(outcome);
        let (status, body) = server.get(&path, Some(&token)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{outcome:?}");
        assert!(body["error"].as_str().is_some());
    }

    // Proxmox could not be reached at all: 503, not "agent not running".
    server.source.set_outcome(Outcome::Unreachable);
    let (status, body) = server.get(&path, Some(&token)).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    let message = body["error"].as_str().expect("error message").to_owned();
    assert!(!message.contains("127.0.0.1"), "{message}");

    // The agent answered but a data read failed: 502 with a sanitized
    // message, no internals.
    server.source.set_outcome(Outcome::DataError);
    let (status, body) = server.get(&path, Some(&token)).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    let message = body["error"].as_str().expect("error message").to_owned();
    assert!(!message.contains("token-secret-xyz"), "{message}");
    assert!(!message.contains("internal detail"), "{message}");
}

#[tokio::test]
async fn nobody_reads_the_guest_info_without_a_session() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (member, _) = server.user("member", false).await;
    let project = server.project(&[(member, "member")]).await;
    let vm = server.vm(project, 10_106).await;
    let (status, _) = server.get(&TestServer::guest_path(project, vm), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(server.source.recorded().is_empty());
}
