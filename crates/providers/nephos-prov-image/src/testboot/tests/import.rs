//! Tests console-only boots and exposes the leased-clone fixture.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Form, Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    routing::{delete, get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::*;
use crate::{
    import::{Error as ImportError, ImportWorker},
    testboot::{VmOps, test_vm_name},
    testutil::{hold_template_vmid, mock_pve},
};

#[test]
fn test_vm_name_carries_the_vmid_and_stays_a_valid_name() {
    let build = uuid::Uuid::now_v7();
    let name = test_vm_name(build, 10_042);
    assert!(name.contains(&build.to_string()) && name.ends_with("-10042"));
    assert!(
        name.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-')),
        "a name Proxmox would take"
    );
}

#[tokio::test]
async fn serial_login_without_an_agent_earns_basic() {
    let (outcome, fake) = run_scripted(Plan {
        agent_up: false,
        serial_login: true,
        ..Default::default()
    })
    .await;
    assert_eq!(outcome.label, TestResult::Basic);
    assert!(outcome.signals.booted && outcome.signals.console);
    assert!(!outcome.signals.agent && !outcome.signals.cloud_init);
    assert_cleaned_up(&fake);
}

#[tokio::test]
async fn graphical_boot_without_serial_or_agent_earns_basic() {
    let (outcome, fake) = run_scripted(Plan {
        agent_up: false,
        graphical_boot: true,
        ..Default::default()
    })
    .await;
    assert_eq!(outcome.label, TestResult::Basic);
    assert!(outcome.signals.booted && outcome.signals.console);
    assert!(!outcome.signals.agent);
    assert_cleaned_up(&fake);
}

#[tokio::test]
async fn occupied_test_vmid_is_never_configured_or_cleaned_up() {
    let (error, fake) = expect_error(Plan {
        occupied_by_another_vm: true,
        ..Default::default()
    })
    .await;
    assert!(matches!(
        error,
        Error::Pve(PveError::Guard(GuardViolation::NotOwned { .. }))
    ));
    assert_eq!(fake.calls(), ["clone 10042", "recover 10042"]);
    assert!(fake.observed().vm_exists);
}

/// A real test boot over a scripted guest with working cloud-init and agent.
impl Plan {
    pub(super) fn check_clone_quorum(&self) -> Result<(), PveError> {
        if self.clone_read_only {
            Err(PveError::ReadOnly)
        } else {
            Ok(())
        }
    }
}

/// An API refusal, as Proxmox answers when it refuses a request itself.
pub(super) fn api_refusal(status: u16, message: &str) -> PveError {
    PveError::Api {
        status,
        message: message.to_owned(),
    }
}

pub(crate) fn read_only_test_boot() -> impl VmOps {
    Fake::scripted(Plan {
        clone_read_only: true,
        ..Plan::default()
    })
}

pub(crate) fn passing_test_boot() -> impl VmOps {
    Fake::scripted(Plan::default())
}

pub(crate) fn interrupted_test_boot() -> Fake {
    Fake::scripted(Plan {
        pause_clone: true,
        ..Plan::default()
    })
}

pub(crate) fn paused_after_clone() -> Fake {
    let fake = Fake::scripted(Plan::default());
    fake.observed.lock().expect("no poisoning").read_only = true;
    fake
}

/// The clone lands, then Proxmox itself refuses the start request: quorum
/// was lost after the client's precheck had passed. The refusal is the real
/// PVE cluster wording, answered with HTTP 500.
pub(crate) fn start_refused_test_boot() -> Fake {
    refusal_test_boot(500, "cluster not ready - no quorum?")
}

/// Proxmox refuses the start request for a plain API error, not quorum.
pub(crate) fn plain_api_refusal_test_boot() -> Fake {
    refusal_test_boot(400, "fake: parameter verification failed")
}

/// Proxmox answers the start with a 500 that is not a quorum refusal.
pub(crate) fn server_error_test_boot() -> Fake {
    refusal_test_boot(500, "fake: internal error")
}

fn refusal_test_boot(status: u16, message: &str) -> Fake {
    let fake = Fake::scripted(Plan::default());
    fake.observed.lock().expect("no poisoning").start_refusal = Some((status, message.to_owned()));
    fake
}

impl Fake {
    pub(super) fn record(&self, call: impl Into<String>) {
        self.observed
            .lock()
            .expect("no poisoning")
            .calls
            .push(call.into());
    }

    pub(crate) fn calls(&self) -> Vec<String> {
        self.observed.lock().expect("no poisoning").calls.clone()
    }

    pub(super) fn observed(&self) -> Observed {
        self.observed.lock().expect("no poisoning").clone()
    }

    pub(crate) fn restore_quorum(&self) {
        let mut o = self.observed.lock().expect("no poisoning");
        o.read_only = false;
        o.start_refusal = None;
    }

    pub(crate) fn clone_started(&self) -> bool {
        self.observed().vm_exists
    }

    pub(crate) fn finish_clone(&self) {
        self.observed.lock().expect("no poisoning").clone_in_flight = false;
    }

    pub(crate) fn clone_deleted(&self) -> bool {
        self.observed().deleted
    }
}

#[tokio::test]
async fn http_start_quorum_refusal_preserves_the_clone_for_retry() {
    check_http_start_refusal("cluster not ready - no quorum?", TestResult::Full).await;
}

#[tokio::test]
async fn unrelated_http_start_500_cleans_up_and_settles_failed() {
    check_http_start_refusal("internal error", TestResult::Failed).await;
}

const TEMPLATE_VMID: i32 = 10_001;

async fn check_http_start_refusal(message: &'static str, expected: TestResult) {
    let Some((_test, db)) = fresh_db().await else {
        assert!(
            std::env::var_os("NEPHOS_TEST_ADMIN_URL").is_none(),
            "test database unavailable"
        );
        return;
    };
    let pool = db.pool();
    let directory = tempfile::tempdir().unwrap();
    let mock = Arc::new(Mutex::new(HttpBoot {
        quorate: true,
        start_error: Some(message),
        ..HttpBoot::default()
    }));
    let (worker, build) =
        ImportWorker::with_downloaded_test_image(pool, directory.path(), async |build, size| {
            mock_pve(boot_router(build, size, mock.clone())).await
        })
        .await;
    hold_template_vmid(pool, TEMPLATE_VMID).await;
    sqlx::query(
        "update image_builds set template_vmid = $2, template_created_at = now() where id = $1",
    )
    .bind(build)
    .bind(TEMPLATE_VMID)
    .execute(pool)
    .await
    .unwrap();

    let run = || tokio::time::timeout(Duration::from_secs(10), worker.run(pool, build));
    // Keep the first status recheck writable so the worker exposes the decoded
    // API error and cleanup would succeed if it mistook this for a plain 500.
    let error = run().await.unwrap().unwrap_err();
    assert!(
        matches!(&error, ImportError::TestBoot(Error::Pve(PveError::Api {
            status: 500, message: decoded
        })) if decoded == message),
        "unexpected worker error: {error:?}"
    );
    // Age the checkpoint so a missing clone can be settled on the next run.
    let (vmid, reserved): (i32, bool) = sqlx::query_as(
        "update image_builds set import_test_started_at = now() - interval '5 minutes'
         where id = $1 and test_result = 'pending'
         returning import_test_vmid, exists (select 1 from vmids where vmid = import_test_vmid)",
    )
    .bind(build)
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(reserved);

    let vmid_on_pve = u32::try_from(vmid).unwrap();
    let keep_clone = expected == TestResult::Full;
    {
        let state = mock.lock().unwrap();
        assert_eq!(state.clones, [vmid_on_pve]);
        assert_eq!(state.starts, [vmid_on_pve]);
        assert_eq!(state.clone.is_some(), keep_clone);
        assert_eq!(state.deleted.is_empty(), keep_clone);
    }

    if keep_clone {
        mock.lock().unwrap().quorate = false;
        assert!(matches!(run().await.unwrap(), Err(ImportError::ReadOnly)));
        let mut state = mock.lock().unwrap();
        assert_eq!(state.starts, [vmid_on_pve]);
        state.quorate = true;
        state.start_error = None;
    }
    run().await.unwrap().unwrap();

    let (label, released): (TestResult, bool) = sqlx::query_as(
        "select test_result, import_test_vmid is null
             and not exists (select 1 from vmids where vmid = $2) from image_builds where id = $1",
    )
    .bind(build)
    .bind(vmid)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(label, expected);
    assert!(released);
    let state = mock.lock().unwrap();
    assert!(state.clone.is_none());
    assert_eq!(state.clones, [vmid_on_pve]);
    assert_eq!(state.deleted, [vmid_on_pve]);
    assert_eq!(
        state.starts,
        vec![vmid_on_pve; if keep_clone { 2 } else { 1 }]
    );
}

type BootState = Arc<Mutex<HttpBoot>>;

#[derive(Default)]
struct HttpBoot {
    quorate: bool,
    start_prechecked: bool,
    start_error: Option<&'static str>,
    clone: Option<CloneForm>,
    running: bool,
    clones: Vec<u32>,
    starts: Vec<u32>,
    deleted: Vec<u32>,
}

#[derive(Deserialize)]
struct CloneForm {
    newid: u32,
    name: String,
}

fn boot_router(build: Uuid, size: usize, mock: BootState) -> Router {
    let guests = Router::new()
        .route(&format!("/{TEMPLATE_VMID}/clone"), post(submit_clone))
        .route(
            "/{vmid}/config",
            get(guest_config).put(async || data(Value::Null)),
        )
        .route("/{vmid}/status/current", get(guest_power))
        .route("/{vmid}/status/start", post(start_clone))
        .route("/{vmid}/status/stop", post(stop_clone))
        .route("/{vmid}", delete(delete_clone))
        .route(
            "/{vmid}/termproxy",
            post(async || {
                data(json!({"user": "nephos@pve!test", "ticket": "test-ticket", "port": 5900}))
            }),
        )
        .route("/{vmid}/agent/ping", post(async || data(Value::Null)))
        .route("/{vmid}/agent/exec", post(async || data(json!({"pid": 1}))))
        .route(
            "/{vmid}/agent/exec-status",
            get(async || data(json!({"exited": 1, "exitcode": 0, "out-data": "status: done"}))),
        );
    let api = Router::new()
        .route("/cluster/status", get(cluster_status))
        .route("/cluster/nextid", get(async |Query(query): Query<HashMap<String, u32>>| {
            data(json!(query["vmid"]))
        }))
        .route("/nodes", get(async || data(json!([{"node": "example-online", "status": "online"}]))))
        .route("/nodes/example-online/tasks", get(async || data(json!([]))))
        .route("/nodes/example-online/tasks/{upid}/status", get(async || {
            data(json!({"status": "stopped", "exitstatus": "OK"}))
        }))
        .route("/nodes/example-online/storage/nas/content", get(async move || {
            data(json!([{"volid": format!("nas:import/nephos-{build}.qcow2"), "content": "import", "size": size}]))
        }))
        .route("/pools/nephos", get(pool_members))
        .nest("/nodes/example-online/qemu", guests)
        .with_state(mock);
    Router::new().nest("/api2/json", api)
}

fn data(value: Value) -> Json<Value> {
    Json(json!({"data": value}))
}

fn boot_task(kind: &str, vmid: u32) -> Json<Value> {
    data(json!(format!(
        "UPID:example-online:0003A2F1:00F4B5C2:6750A1B3:{kind}:{vmid}:nephos@pve!test:"
    )))
}

async fn cluster_status(State(mock): State<BootState>) -> Json<Value> {
    let mut state = mock.lock().unwrap();
    state.start_prechecked = state.quorate;
    data(json!([{"type": "cluster", "name": "example", "quorate": u8::from(state.quorate)}]))
}

async fn pool_members(State(mock): State<BootState>) -> Json<Value> {
    let member = |vmid| json!({"type": "qemu", "vmid": vmid, "node": "example-online"});
    let mut members = vec![member(TEMPLATE_VMID as u32)];
    if let Some(clone) = &mock.lock().unwrap().clone {
        members.push(member(clone.newid));
    }
    data(json!({"members": members}))
}

async fn guest_config(State(mock): State<BootState>, Path(vmid): Path<u32>) -> Json<Value> {
    if vmid == TEMPLATE_VMID as u32 {
        return data(json!({"tags": pve_client::DEFAULT_TAG, "template": 1}));
    }
    let state = mock.lock().unwrap();
    let clone = state.clone.as_ref().unwrap();
    assert_eq!(clone.newid, vmid);
    data(json!({"tags": pve_client::DEFAULT_TAG, "name": clone.name}))
}

async fn submit_clone(State(mock): State<BootState>, Form(clone): Form<CloneForm>) -> Json<Value> {
    let mut state = mock.lock().unwrap();
    assert!(state.clone.is_none());
    state.clones.push(clone.newid);
    state.clone = Some(clone);
    boot_task("qmclone", TEMPLATE_VMID as u32)
}

async fn guest_power(State(mock): State<BootState>, Path(vmid): Path<u32>) -> Json<Value> {
    let mut state = mock.lock().unwrap();
    assert_eq!(state.clone.as_ref().unwrap().newid, vmid);
    // START must pass a fresh quorum check after reading the guest's power state.
    state.start_prechecked = false;
    let power = if state.running { "running" } else { "stopped" };
    data(json!({"status": power}))
}

async fn start_clone(
    State(mock): State<BootState>,
    Path(vmid): Path<u32>,
) -> (StatusCode, Json<Value>) {
    let mut state = mock.lock().unwrap();
    assert!(std::mem::take(&mut state.start_prechecked));
    assert_eq!(state.clone.as_ref().unwrap().newid, vmid);
    state.starts.push(vmid);
    if let Some(message) = state.start_error {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"data": null, "message": message})),
        );
    }
    state.running = true;
    (StatusCode::OK, boot_task("qmstart", vmid))
}

async fn stop_clone(State(mock): State<BootState>, Path(vmid): Path<u32>) -> Json<Value> {
    let mut state = mock.lock().unwrap();
    assert_eq!(state.clone.as_ref().unwrap().newid, vmid);
    state.running = false;
    boot_task("qmstop", vmid)
}

async fn delete_clone(State(mock): State<BootState>, Path(vmid): Path<u32>) -> Json<Value> {
    let mut state = mock.lock().unwrap();
    assert!(!state.running);
    assert_eq!(state.clone.take().unwrap().newid, vmid);
    state.deleted.push(vmid);
    boot_task("qmdestroy", vmid)
}
