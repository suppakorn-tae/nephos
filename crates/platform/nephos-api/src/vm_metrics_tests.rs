//! Tests for the VM metrics route: members read a series for every timeframe,
//! non-members and unknown VMs get 404 without Proxmox being asked, and
//! Proxmox failures map to clean answers. They go through the real router and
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
use pve_client::{GuardViolation, RrdConsolidation, RrdPoint, RrdTimeframe};
use serde_json::Value;
use sha2::{Digest, Sha256};
use time::{Duration, OffsetDateTime};
use tower::ServiceExt as _;
use uuid::Uuid;

use super::*;

/// What the fake source answers with.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Outcome {
    /// The canned series.
    #[default]
    Ok,
    /// Proxmox answered 500 with internals that must not leak.
    ApiError,
    /// The isolation guard refused: the VM left the Nephos pool.
    GuardViolation,
    /// Proxmox answered 404: the VM is gone.
    NotFound,
}

/// Makes project names unique within the process (each test gets its own
/// database, but one test may create several projects).
static PROJECT_SEQ: AtomicU64 = AtomicU64::new(0);

/// A fake RRD source: records every call and answers with the canned series
/// or an injected Proxmox failure.
#[derive(Default)]
struct FakeSource {
    calls: Mutex<Vec<(u32, RrdTimeframe, Option<RrdConsolidation>)>>,
    outcome: Mutex<Outcome>,
}

impl FakeSource {
    fn recorded(&self) -> Vec<(u32, RrdTimeframe, Option<RrdConsolidation>)> {
        self.calls.lock().expect("calls").clone()
    }

    fn set_outcome(&self, outcome: Outcome) {
        *self.outcome.lock().expect("outcome") = outcome;
    }
}

#[async_trait::async_trait]
impl VmMetricsSource for FakeSource {
    async fn vm_rrddata(
        &self,
        vmid: u32,
        timeframe: RrdTimeframe,
        cf: Option<RrdConsolidation>,
    ) -> pve_client::Result<Vec<RrdPoint>> {
        self.calls
            .lock()
            .expect("calls")
            .push((vmid, timeframe, cf));
        match *self.outcome.lock().expect("outcome") {
            Outcome::Ok => Ok(canned_points()),
            Outcome::ApiError => Err(pve_client::Error::Api {
                status: 500,
                message: "internal detail: token-secret-xyz".to_owned(),
            }),
            Outcome::GuardViolation => Err(pve_client::Error::Guard(GuardViolation::NotInPool {
                vmid,
                pool: "nephos".to_owned(),
            })),
            Outcome::NotFound => Err(pve_client::Error::Api {
                status: 404,
                message: "no such file".to_owned(),
            }),
        }
    }
}

/// The series every successful read answers with: one full sample and one
/// sample Proxmox reported nothing for.
fn canned_points() -> Vec<RrdPoint> {
    vec![
        RrdPoint {
            time: 1_700_000_000,
            cpu: Some(0.25),
            mem: Some(1_073_741_824.0),
            maxmem: Some(2_147_483_648.0),
            disk: Some(5_368_709_120.0),
            maxdisk: Some(10_737_418_240.0),
            netin: Some(1024.0),
            netout: Some(2048.0),
            diskread: Some(4096.0),
            diskwrite: Some(8192.0),
            uptime: Some(3600.0),
        },
        RrdPoint {
            time: 1_700_000_060,
            ..RrdPoint::default()
        },
    ]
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
        let state = AppState::new(db).with_vm_metrics(source.clone());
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
        let token = format!("vm-metrics-{username}-session");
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
    /// so they are not enforced (the console tests' pattern).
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

    fn metrics_path(project: Uuid, vm: Uuid) -> String {
        format!("/api/projects/{project}/vm/{vm}/metrics")
    }
}

#[tokio::test]
async fn a_member_reads_a_series_for_every_timeframe() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (member, token) = server.user("member", false).await;
    let (viewer, viewer_token) = server.user("viewer", false).await;
    let project = server
        .project(&[(member, "member"), (viewer, "viewer")])
        .await;
    let vm = server.vm(project, 10_001).await;
    let path = TestServer::metrics_path(project, vm);

    // Every timeframe the client defines, plus the default when none is sent.
    let cases: &[(&str, RrdTimeframe, Option<RrdConsolidation>)] = &[
        ("", RrdTimeframe::Hour, None),
        ("?timeframe=hour", RrdTimeframe::Hour, None),
        ("?timeframe=day", RrdTimeframe::Day, None),
        ("?timeframe=week", RrdTimeframe::Week, None),
        ("?timeframe=month", RrdTimeframe::Month, None),
        ("?timeframe=year", RrdTimeframe::Year, None),
        (
            "?timeframe=week&cf=max",
            RrdTimeframe::Week,
            Some(RrdConsolidation::Max),
        ),
        (
            "?timeframe=day&cf=average",
            RrdTimeframe::Day,
            Some(RrdConsolidation::Average),
        ),
    ];
    for (suffix, expected, expected_cf) in cases {
        let (status, body) = server.get(&(path.clone() + suffix), Some(&token)).await;
        assert_eq!(status, StatusCode::OK, "{suffix}: {body}");
        assert_eq!(body["vm"], serde_json::json!(vm.to_string()));
        assert_eq!(body["vmid"], serde_json::json!(10_001));
        assert_eq!(
            body["timeframe"],
            serde_json::json!(expected.as_str()),
            "{suffix}"
        );
        // The thin projection: one point per Proxmox sample, nulls kept.
        assert_eq!(body["points"].as_array().map(Vec::len), Some(2), "{suffix}");
        assert_eq!(body["points"][0]["time"], serde_json::json!(1_700_000_000));
        assert_eq!(body["points"][0]["cpu"], serde_json::json!(0.25));
        assert_eq!(body["points"][0]["netin"], serde_json::json!(1024.0));
        assert!(body["points"][1]["cpu"].is_null(), "{suffix}");
        // The source was asked for exactly this VM, timeframe and cf.
        let calls = server.source.recorded();
        let last = calls.last().expect("a call was recorded");
        assert_eq!(last.0, 10_001, "{suffix}");
        assert_eq!(&last.1, expected, "{suffix}");
        assert_eq!(&last.2, expected_cf, "{suffix}");
    }

    // A Viewer is read-only but may read the series.
    let (status, _) = server
        .get(&(path + "?timeframe=month"), Some(&viewer_token))
        .await;
    assert_eq!(status, StatusCode::OK);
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
    let vm = server.vm(project, 10_002).await;
    let foreign = server.vm(other, 10_003).await;

    // Not a member: the same 404 as everything else.
    let (status, body) = server
        .get(
            &TestServer::metrics_path(project, vm),
            Some(&stranger_token),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(body["error"].as_str().is_some());
    // A member asking about a VM another project owns: also 404.
    let (status, _) = server
        .get(&TestServer::metrics_path(project, foreign), Some(&token))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // An unknown VM id in a project the caller belongs to: 404.
    let (status, _) = server
        .get(
            &TestServer::metrics_path(project, Uuid::now_v7()),
            Some(&token),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // A malformed VM id never reaches the handler (a routing rejection).
    let (status, _) = server
        .get(
            &format!("/api/projects/{project}/vm/not-a-uuid/metrics"),
            Some(&token),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    // None of the refusals above asked Proxmox for anything.
    assert!(server.source.recorded().is_empty());
    // The member's own VM works, proving the 404s were scoping.
    let (status, _) = server
        .get(&TestServer::metrics_path(project, vm), Some(&token))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(server.source.recorded().len(), 1);
}

#[tokio::test]
async fn proxmox_failures_map_to_clean_answers() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (member, token) = server.user("member", false).await;
    let project = server.project(&[(member, "member")]).await;
    let vm = server.vm(project, 10_004).await;
    let path = TestServer::metrics_path(project, vm);

    // Proxmox answered 500: 502 with a sanitized message, no internals.
    server.source.set_outcome(Outcome::ApiError);
    let (status, body) = server.get(&path, Some(&token)).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    let message = body["error"].as_str().expect("error message").to_owned();
    assert!(!message.contains("token-secret-xyz"), "{message}");
    assert!(!message.contains("internal detail"), "{message}");

    // The guard refused (the VM left the pool) and Proxmox answered 404:
    // both are the same 404 as an unknown VM.
    for outcome in [Outcome::GuardViolation, Outcome::NotFound] {
        server.source.set_outcome(outcome);
        let (status, body) = server.get(&path, Some(&token)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{outcome:?}");
        assert!(body["error"].as_str().is_some());
    }
}

#[tokio::test]
async fn invalid_timeframe_or_consolidation_is_400() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (member, token) = server.user("member", false).await;
    let project = server.project(&[(member, "member")]).await;
    let vm = server.vm(project, 10_005).await;
    let path = TestServer::metrics_path(project, vm);

    for suffix in [
        "?timeframe=decade",
        "?timeframe=",
        "?cf=median",
        "?cf=Average",
    ] {
        let (status, body) = server.get(&(path.clone() + suffix), Some(&token)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{suffix}: {body}");
        assert!(body["error"].as_str().is_some());
    }
    assert!(server.source.recorded().is_empty());
}

#[tokio::test]
async fn nobody_reads_a_series_without_a_session() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (member, _) = server.user("member", false).await;
    let project = server.project(&[(member, "member")]).await;
    let vm = server.vm(project, 10_006).await;
    let (status, _) = server
        .get(&TestServer::metrics_path(project, vm), None)
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(server.source.recorded().is_empty());
}
