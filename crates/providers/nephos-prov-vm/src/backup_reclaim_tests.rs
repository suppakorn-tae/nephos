//! Tests of the archive delete behind the project teardown: the guarded delete runs once and is waited on, an archive that is already gone succeeds without a mutation, and a refusal from Proxmox is an error that keeps the archive recorded.

use std::sync::{Arc, Mutex};

use axum::{
    Json, Router,
    extract::State,
    http::{Method, StatusCode, Uri},
    response::IntoResponse,
};
use nephos_engine::backup_reclaim::{ArchiveError, BackupArchives};
use serde_json::{Value, json};
use tokio::net::TcpListener;

use crate::backups::PveBackups;

const VOLID: &str = "nas-backup:backup/vzdump-qemu-10001-2026_01_01-010000.vma.zst";
const UPID: &str = "UPID:node-1:0000000A:0000000B:6750A1B3:imgdel:10001:nephos@pve!panel:";

#[derive(Default)]
struct Inner {
    archives: Vec<String>,
    mutations: Vec<String>,
    fail_delete: bool,
}

async fn handler(
    State(inner): State<Arc<Mutex<Inner>>>,
    method: Method,
    uri: Uri,
) -> axum::response::Response {
    let path = uri.path().strip_prefix("/api2/json").unwrap_or(uri.path());
    let path = path.replace("%3A", ":").replace("%2F", "/");
    let mut inner = inner.lock().expect("inner");
    let reply = |data: Value| Json(json!({"data": data})).into_response();
    match (method.as_str(), path.as_str()) {
        ("GET", "/nodes") => reply(json!([{"node": "node-1", "status": "online"}])),
        ("GET", "/nodes/node-1/storage/nas-backup/content") => reply(json!(
            inner
                .archives
                .iter()
                .map(|volid| json!({"volid": volid, "format": "vma.zst", "content": "backup"}))
                .collect::<Vec<_>>()
        )),
        ("DELETE", path) if path.starts_with("/nodes/node-1/storage/nas-backup/content/") => {
            inner.mutations.push(path.to_owned());
            if inner.fail_delete {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({"message": "storage is unavailable"})),
                )
                    .into_response();
            }
            inner.archives.clear();
            reply(json!(UPID))
        }
        ("GET", path) if path.starts_with("/nodes/node-1/tasks/") => {
            reply(json!({"status": "stopped", "exitstatus": "OK"}))
        }
        _ => StatusCode::NOT_IMPLEMENTED.into_response(),
    }
}

async fn start(archives: &[&str]) -> (PveBackups, Arc<Mutex<Inner>>) {
    let inner = Arc::new(Mutex::new(Inner {
        archives: archives.iter().map(|volid| (*volid).to_owned()).collect(),
        ..Inner::default()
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
    (PveBackups::from_client(client), inner)
}

#[tokio::test]
async fn deleting_an_archive_twice_deletes_it_once() {
    let (backups, inner) = start(&[VOLID]).await;
    backups.delete_archive(VOLID, 10_001).await.expect("first");
    backups.delete_archive(VOLID, 10_001).await.expect("again");
    let inner = inner.lock().expect("inner");
    assert_eq!(inner.mutations.len(), 1, "{:?}", inner.mutations);
    assert!(inner.archives.is_empty());
}

#[tokio::test]
async fn a_failed_delete_is_an_error() {
    let (backups, inner) = start(&[VOLID]).await;
    inner.lock().expect("inner").fail_delete = true;
    let error = backups
        .delete_archive(VOLID, 10_001)
        .await
        .expect_err("the delete fails");
    assert!(matches!(error, ArchiveError::Failed(_)), "{error:?}");
}

#[tokio::test]
async fn an_archive_of_another_vmid_is_refused_without_a_request() {
    let (backups, inner) = start(&[VOLID]).await;
    backups
        .delete_archive(VOLID, 10_002)
        .await
        .expect_err("the record names another VMID");
    assert!(inner.lock().expect("inner").mutations.is_empty());
}
