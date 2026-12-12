//! Tests for the backup operations: a back up now queues exactly one vzdump
//! task and answers with the new backup file, the list finds only this
//! Virtual Machine's backups (newest first), a restore runs once at a fresh
//! VMID and is refused when that VMID is already a Nephos Virtual Machine,
//! and a VM outside the pool is refused before any mutation. They run
//! `PveBackups` against a fake Proxmox server (the snapshots tests' pattern),
//! so no real cluster is involved.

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

use crate::backups::{BackupNowSpec, PveBackups, RestoreBackupSpec, VmBackups};

const VMID: u32 = 10_001;
const OTHER_VMID: u32 = 10_002;
const FRESH_VMID: u32 = 10_050;
const NODE: &str = "node-1";
const TAG: &str = "nephos-managed";
const STORAGE: &str = "nas-backup";
const UPID_VZDUMP: &str = "UPID:node-1:0000000A:0000000B:6750A1B3:vzdump:10001:nephos@pve!panel:";
const UPID_RESTORE: &str =
    "UPID:node-1:0000000A:0000000B:6750A1B4:qmrestore:10050:nephos@pve!panel:";
/// The backup file the fake vzdump creates for VMID.
fn new_vol_id(vmid: u32, seq: u32) -> String {
    format!("nas-backup:backup/vzdump-qemu-{vmid}-2026_01_0{seq}-01000{seq}.vma.zst")
}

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
    /// The VMIDs in the Nephos pool (the guard's membership read).
    pool: Vec<u32>,
    /// The backup files on the storage: (volid, size in bytes).
    backups: Vec<(String, u64)>,
    /// How many backups this Virtual Machine's vzdump created so far.
    vzdump_seq: u32,
}

/// A fake Proxmox: the guard reads (pool, config), the vzdump/restore
/// endpoints, the storage content listing and the task status.
#[derive(Clone)]
struct Fake {
    inner: Arc<Mutex<FakeInner>>,
    client: pve_client::PveClient,
}

impl Fake {
    async fn start() -> Self {
        let inner = Arc::new(Mutex::new(FakeInner {
            pool: vec![VMID],
            // An older backup of this VM and one of another VM.
            backups: vec![(new_vol_id(VMID, 0), 500), (new_vol_id(OTHER_VMID, 1), 700)],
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

    fn backups(&self) -> PveBackups {
        PveBackups::from_client(self.client.clone())
    }

    /// Puts `vmid` into the Nephos pool (the guard then accepts it).
    fn with_pool_vm(self, vmid: u32) -> Self {
        self.inner.lock().expect("inner").pool.push(vmid);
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
    let reply = |data: Value| Json(json!({"data": data})).into_response();
    let task_ok = |upid: &str| -> axum::response::Response {
        let _ = upid;
        Json(json!({"data": {"status": "stopped", "exitstatus": "OK"}})).into_response()
    };

    match (method.as_str(), path.as_str()) {
        // The guard: pool membership and the tag.
        ("GET", "/pools/nephos") => {
            let members: Vec<Value> = guard
                .pool
                .iter()
                .map(|vmid| {
                    json!({"id": format!("qemu/{vmid}"), "type": "qemu", "vmid": vmid, "node": NODE})
                })
                .collect();
            reply(json!({"members": members}))
        }
        ("GET", path)
            if path.starts_with(&format!("/nodes/{NODE}/qemu/")) && path.ends_with("/config") =>
        {
            reply(json!({"name": "vm-1", "cores": 2, "tags": TAG}))
        }
        // The backup endpoints.
        ("POST", path) if path.ends_with("/vzdump") => {
            let vmid = path
                .trim_start_matches("/nodes/node-1/qemu/")
                .trim_end_matches("/vzdump")
                .parse::<u32>()
                .unwrap_or(0);
            guard.vzdump_seq += 1;
            let size = 1_000 + u64::from(guard.vzdump_seq);
            let volid = new_vol_id(vmid, guard.vzdump_seq);
            guard.backups.push((volid, size));
            reply(json!(UPID_VZDUMP))
        }
        ("POST", path) if path.ends_with("/restore") => reply(json!(UPID_RESTORE)),
        ("GET", path) if path.starts_with(&format!("/nodes/{NODE}/storage/")) => {
            let volumes: Vec<Value> = guard
                .backups
                .iter()
                .map(|(volid, size)| {
                    json!({"volid": volid, "size": size, "format": "zst", "content": "backup"})
                })
                .collect();
            reply(json!(volumes))
        }
        // Task status: every task finished with OK.
        ("GET", path) if path.starts_with(&format!("/nodes/{NODE}/tasks/")) => task_ok(path),
        _ => (
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({"message": format!("no route for {} {path}", method)})),
        )
            .into_response(),
    }
}

#[tokio::test]
async fn back_up_now_queues_one_task_and_returns_the_new_backup() {
    let fake = Fake::start().await;
    let spec = BackupNowSpec {
        storage: STORAGE.to_owned(),
        mode: Some("snapshot".to_owned()),
    };
    let entry = fake
        .backups()
        .back_up_now(VMID, &spec)
        .await
        .expect("back up");

    // Exactly one vzdump task, with the storage and the mode.
    let mutations = fake.mutations();
    assert_eq!(
        mutations,
        vec![format!("POST /nodes/{NODE}/qemu/{VMID}/vzdump")]
    );
    let request = fake
        .log()
        .into_iter()
        .find(|r| r.method == "POST" && r.path.ends_with("/vzdump"))
        .expect("a vzdump request");
    assert!(
        request.body.contains(&format!("storage={STORAGE}")),
        "{}",
        request.body
    );
    assert!(request.body.contains("mode=snapshot"), "{}", request.body);

    // The answer is the file this run created, not the older one.
    assert_eq!(entry.vmid, VMID);
    assert_eq!(entry.volid, new_vol_id(VMID, 1));
    assert_eq!(entry.size, Some(1_001));
    // The task was waited on.
    assert!(
        fake.log()
            .iter()
            .any(|r| r.method == "GET" && r.path.contains(&format!("/tasks/{UPID_VZDUMP}"))),
        "the vzdump task was waited on"
    );
}

#[tokio::test]
async fn list_backups_finds_only_this_vms_backups_newest_first() {
    let fake = Fake::start().await;
    let entries = fake
        .backups()
        .list_backups(VMID, STORAGE)
        .await
        .expect("list");

    // Only this VM's backups: the other VM's file and nothing started.
    assert!(entries.iter().all(|e| e.vmid == VMID));
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].volid, new_vol_id(VMID, 0));
    assert!(!fake.mutations().iter().any(|m| m.contains("/vzdump")));

    // After a new backup, the list is newest first.
    fake.backups()
        .back_up_now(
            VMID,
            &BackupNowSpec {
                storage: STORAGE.to_owned(),
                mode: None,
            },
        )
        .await
        .expect("back up");
    let entries = fake
        .backups()
        .list_backups(VMID, STORAGE)
        .await
        .expect("list");
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].volid, new_vol_id(VMID, 1));
    assert_eq!(entries[1].volid, new_vol_id(VMID, 0));
}

#[tokio::test]
async fn restore_backup_restores_once_at_the_fresh_vmid() {
    let fake = Fake::start().await;
    let spec = RestoreBackupSpec {
        storage: STORAGE.to_owned(),
        file: "backup/vzdump-qemu-10001-2026_01_00-010000.vma.zst".to_owned(),
        bwlimit: None,
        format: None,
    };
    fake.backups()
        .restore_backup(VMID, FRESH_VMID, &spec)
        .await
        .expect("restore");

    // Exactly one restore request, at the fresh VMID, with the file.
    let mutations = fake.mutations();
    assert_eq!(
        mutations,
        vec![format!("POST /nodes/{NODE}/qemu/{FRESH_VMID}/restore")]
    );
    let request = fake
        .log()
        .into_iter()
        .find(|r| r.method == "POST" && r.path.ends_with("/restore"))
        .expect("a restore request");
    assert!(
        request.body.contains(&format!("storage={STORAGE}")),
        "{}",
        request.body
    );
    assert!(
        request.body.contains("backup%2Fvzdump-qemu-10001")
            || request.body.contains("backup/vzdump-qemu-10001"),
        "{}",
        request.body
    );
    // The restore task was waited on.
    assert!(
        fake.log()
            .iter()
            .any(|r| r.method == "GET" && r.path.contains(&format!("/tasks/{UPID_RESTORE}"))),
        "the restore task was waited on"
    );
}

#[tokio::test]
async fn restore_is_refused_when_the_vmid_is_already_a_nephos_vm() {
    let fake = Fake::start().await.with_pool_vm(FRESH_VMID);
    let spec = RestoreBackupSpec {
        storage: STORAGE.to_owned(),
        file: "backup/vzdump-qemu-10001-2026_01_00-010000.vma.zst".to_owned(),
        bwlimit: None,
        format: None,
    };
    let error = fake
        .backups()
        .restore_backup(VMID, FRESH_VMID, &spec)
        .await
        .expect_err("a restore never overwrites an existing VM");
    assert!(
        format!("{error}").contains("fresh VMID"),
        "the refusal says why: {error}"
    );
    // No restore request was sent.
    assert!(!fake.mutations().iter().any(|m| m.contains("/restore")));
}

#[tokio::test]
async fn a_vm_outside_the_pool_is_refused_before_any_mutation() {
    let fake = Fake::start().await;
    let spec = BackupNowSpec {
        storage: STORAGE.to_owned(),
        mode: None,
    };
    let error = fake
        .backups()
        .back_up_now(OTHER_VMID, &spec)
        .await
        .expect_err("10002 is not in the Nephos pool");
    let _ = error;
    // Zero mutating requests: the guard refused before anything was sent.
    assert!(fake.mutations().is_empty(), "{:?}", fake.mutations());
}
