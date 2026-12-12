//! Tests for the snapshot operations: the roll back of a running Virtual
//! Machine stops it first and says so, a stopped VM rolls back without a
//! stop, create passes the name and the RAM flag through, and deleting a
//! missing snapshot is a clean no-op. They run `PveSnapshots` against a fake
//! Proxmox server (the lifecycle tests' pattern, self-contained here), so no
//! real cluster is involved.

use std::sync::{Arc, Mutex};

use axum::{
    Json, Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, Method, StatusCode, Uri},
    response::IntoResponse,
};
use serde_json::{Value, json};
use tokio::net::TcpListener;

use crate::snapshots::{PveSnapshots, SnapshotSpec, VmSnapshots};

const VMID: u32 = 10_001;
const NODE: &str = "node-1";
const TAG: &str = "nephos-managed";
const UPID_SHUTDOWN: &str =
    "UPID:node-1:0000000A:0000000B:6750A1B3:qmshutdown:10001:nephos@pve!panel:";
const UPID_STOP: &str = "UPID:node-1:0000000A:0000000B:6750A1B4:qmstop:10001:nephos@pve!panel:";
const UPID_SNAPSHOT: &str =
    "UPID:node-1:0000000A:0000000B:6750A1B5:qmsnapshot:10001:nephos@pve!panel:";
const UPID_DELETE: &str =
    "UPID:node-1:0000000A:0000000B:6750A1B6:qmdestroy:10001:nephos@pve!panel:";
const UPID_ROLLBACK: &str =
    "UPID:node-1:0000000A:0000000B:6750A1B7:qmrollback:10001:nephos@pve!panel:";

/// One request the fake saw: method, path and form body.
#[derive(Clone, Debug)]
struct Req {
    method: String,
    path: String,
    body: String,
}

#[derive(Default)]
struct FakeInner {
    log: Vec<Req>,
    /// Whether the VM runs: `status/current` reports it, power requests flip
    /// it.
    running: bool,
    /// The guest ignores ACPI: the shutdown task fails, the VM stays running.
    ignore_shutdown: bool,
    /// The snapshots Proxmox holds, by name.
    snapshots: Vec<String>,
}

/// A fake Proxmox: the guard reads (pool, config), the power endpoints and
/// the snapshot endpoints of one Nephos VM.
#[derive(Clone)]
struct Fake {
    inner: Arc<Mutex<FakeInner>>,
    client: pve_client::PveClient,
}

impl Fake {
    async fn start() -> Self {
        let inner = Arc::new(Mutex::new(FakeInner {
            running: false,
            snapshots: vec!["before-upgrade".to_owned()],
            ..FakeInner::default()
        }));
        let app = Router::new().fallback(handler).with_state(inner.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            axum::serve(listener, app).await.expect("serve");
        });
        let config =
            pve_client::Config::new(&format!("http://{addr}"), "nephos@pve!test", "test-secret")
                .expect("config");
        let client = pve_client::PveClient::new(config).expect("client");
        Self { inner, client }
    }

    fn snapshots(&self) -> PveSnapshots {
        PveSnapshots::from_client(self.client.clone())
    }

    fn running(self) -> Self {
        self.inner.lock().expect("inner").running = true;
        self
    }

    fn ignore_shutdown(self) -> Self {
        self.inner.lock().expect("inner").ignore_shutdown = true;
        self
    }

    fn log(&self) -> Vec<Req> {
        self.inner.lock().expect("inner").log.clone()
    }

    /// The paths of the mutating requests, in order.
    fn mutations(&self) -> Vec<String> {
        self.log()
            .into_iter()
            .filter(|r| r.method != "GET")
            .map(|r| format!("{} {}", r.method, r.path))
            .collect()
    }
}

fn power_json(running: bool) -> Value {
    if running {
        json!({"status": "running", "qmpstatus": "running", "uptime": 100u64})
    } else {
        json!({"status": "stopped", "qmpstatus": "stopped", "uptime": null})
    }
}

async fn handler(
    State(inner): State<Arc<Mutex<FakeInner>>>,
    method: Method,
    uri: Uri,
    _headers: HeaderMap,
    body: Bytes,
) -> axum::response::Response {
    let path = uri
        .path()
        .strip_prefix("/api2/json")
        .unwrap_or(uri.path())
        .to_owned();
    let body = String::from_utf8_lossy(&body).into_owned();
    let mut guard = inner.lock().expect("inner");
    guard.log.push(Req {
        method: method.to_string(),
        path: path.clone(),
        body,
    });
    let base = format!("/nodes/{NODE}/qemu/{VMID}");
    let reply = |data: Value| Json(json!({"data": data})).into_response();
    let task_ok = |_upid: &str| -> axum::response::Response {
        Json(json!({"data": {"status": "stopped", "exitstatus": "OK"}})).into_response()
    };

    match (method.as_str(), path.as_str()) {
        // The guard: pool membership and the tag.
        ("GET", "/pools/nephos") => reply(json!({"members": [
            {"id": format!("qemu/{VMID}"), "type": "qemu", "vmid": VMID, "node": NODE}
        ]})),
        ("GET", path) if path == format!("{base}/config") => {
            reply(json!({"name": format!("vm-{VMID}"), "cores": 2, "tags": TAG}))
        }
        // The power state and the power requests that flip it.
        ("GET", path) if path == format!("{base}/status/current") => {
            reply(power_json(guard.running))
        }
        ("POST", path) if path == format!("{base}/status/shutdown") => {
            if !guard.ignore_shutdown {
                guard.running = false;
            }
            reply(json!(UPID_SHUTDOWN))
        }
        ("POST", path) if path == format!("{base}/status/stop") => {
            guard.running = false;
            reply(json!(UPID_STOP))
        }
        // The snapshot endpoints.
        ("POST", path) if path == format!("{base}/snapshot") => {
            let name = guard
                .log
                .last()
                .and_then(|r| {
                    r.body
                        .split('&')
                        .find_map(|part| part.strip_prefix("snapname="))
                        .map(str::to_owned)
                })
                .unwrap_or_default();
            if guard.snapshots.contains(&name) {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"data": null, "message": "duplicate snapshot name"})),
                )
                    .into_response();
            }
            guard.snapshots.push(name);
            reply(json!(UPID_SNAPSHOT))
        }
        ("DELETE", path) if path.starts_with(&format!("{base}/snapshot/")) => {
            let name = path.rsplit('/').next().unwrap_or_default();
            if !guard.snapshots.iter().any(|s| s == name) {
                return (
                    StatusCode::NOT_FOUND,
                    Json(json!({"data": null, "message": "no such snapshot"})),
                )
                    .into_response();
            }
            guard.snapshots.retain(|s| s != name);
            reply(json!(UPID_DELETE))
        }
        ("POST", path) if path.ends_with("/rollback") => {
            let name = path.rsplit('/').nth(1).unwrap_or_default().to_owned();
            if !guard.snapshots.contains(&name) {
                return (
                    StatusCode::NOT_FOUND,
                    Json(json!({"data": null, "message": "no such snapshot"})),
                )
                    .into_response();
            }
            reply(json!(UPID_ROLLBACK))
        }
        // Task status: the shutdown task fails when the guest ignored it.
        ("GET", path) if path.starts_with(&format!("/nodes/{NODE}/tasks/")) => {
            if path == format!("/nodes/{NODE}/tasks/{UPID_SHUTDOWN}/status")
                && guard.ignore_shutdown
            {
                return Json(json!({"data": {
                    "status": "stopped",
                    "exitstatus": "Guest hasn't shut down in time"
                }}))
                .into_response();
            }
            task_ok(path)
        }
        _ => (
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({"message": format!("no route for {} {path}", method)})),
        )
            .into_response(),
    }
}

#[tokio::test]
async fn rollback_of_a_running_vm_stops_it_first_and_says_so() {
    let fake = Fake::start().await.running();
    let outcome = fake
        .snapshots()
        .rollback_snapshot(VMID, "before-upgrade")
        .await;
    let outcome = outcome.expect("rollback");
    assert!(
        outcome.stopped_first,
        "the VM was running: it must be stopped"
    );
    let mutations = fake.mutations();
    let stop_at = mutations
        .iter()
        .position(|m| m.contains("/status/shutdown") || m.contains("/status/stop"))
        .expect("a stop request");
    let rollback_at = mutations
        .iter()
        .position(|m| m.contains("/rollback"))
        .expect("a rollback request");
    assert!(
        stop_at < rollback_at,
        "the stop must come before the rollback: {mutations:?}"
    );
    assert!(
        !fake.inner.lock().expect("inner").running,
        "the VM stays stopped"
    );
}

#[tokio::test]
async fn rollback_of_a_stopped_vm_does_not_stop_anything() {
    let fake = Fake::start().await;
    let outcome = fake
        .snapshots()
        .rollback_snapshot(VMID, "before-upgrade")
        .await;
    let outcome = outcome.expect("rollback");
    assert!(
        !outcome.stopped_first,
        "the VM was stopped: nothing to stop"
    );
    assert!(
        !fake.mutations().iter().any(|m| m.contains("/status/")),
        "no power request: {:?}",
        fake.mutations()
    );
}

#[tokio::test]
async fn rollback_falls_back_to_a_hard_stop_when_the_guest_ignores_shutdown() {
    let fake = Fake::start().await.running().ignore_shutdown();
    let outcome = fake
        .snapshots()
        .rollback_snapshot(VMID, "before-upgrade")
        .await;
    let outcome = outcome.expect("rollback");
    assert!(outcome.stopped_first);
    let mutations = fake.mutations();
    let shutdown_at = mutations
        .iter()
        .position(|m| m.contains("/status/shutdown"))
        .expect("a shutdown request");
    let stop_at = mutations
        .iter()
        .position(|m| m.contains("/status/stop"))
        .expect("the hard stop fallback");
    assert!(shutdown_at < stop_at, "{mutations:?}");
}

#[tokio::test]
async fn create_passes_the_name_and_the_ram_flag() {
    let fake = Fake::start().await;
    let spec = SnapshotSpec {
        name: "with-ram".to_owned(),
        vmstate: Some(true),
        description: Some("memory included".to_owned()),
    };
    fake.snapshots()
        .create_snapshot(VMID, &spec)
        .await
        .expect("create");
    let request = fake
        .log()
        .into_iter()
        .find(|r| r.method == "POST" && r.path.ends_with("/snapshot"))
        .expect("a snapshot request");
    assert!(
        request.body.contains("snapname=with-ram"),
        "{}",
        request.body
    );
    assert!(request.body.contains("vmstate=1"), "{}", request.body);
    assert!(
        request.body.contains("description=memory+included")
            || request.body.contains("description=memory%20included"),
        "{}",
        request.body
    );
}

#[tokio::test]
async fn delete_of_a_missing_snapshot_is_a_clean_no_op() {
    let fake = Fake::start().await;
    let deleted = fake
        .snapshots()
        .delete_snapshot(VMID, "never-existed")
        .await
        .expect("delete");
    assert!(!deleted, "a missing snapshot reports false, not an error");
}

#[tokio::test]
async fn delete_removes_the_snapshot_and_waits_for_the_task() {
    let fake = Fake::start().await;
    let deleted = fake
        .snapshots()
        .delete_snapshot(VMID, "before-upgrade")
        .await
        .expect("delete");
    assert!(deleted);
    assert!(
        fake.inner.lock().expect("inner").snapshots.is_empty(),
        "Proxmox no longer holds the snapshot"
    );
}
