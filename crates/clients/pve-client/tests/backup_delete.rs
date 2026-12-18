//! Backup archive delete tests: only a vzdump archive of the named Nephos-range VMID in the
//! storage's `backup/` directory is deleted, and a missing archive counts as gone only when
//! every node could be asked.

mod common;

use common::{Fake, UPID};
use pve_client::{Error, GuardViolation};
use serde_json::{Value, json};

const STORAGE: &str = "backup-nfs";
const VOLID: &str = "backup-nfs:backup/vzdump-qemu-10001-2024_01_01-010000.vma.zst";
const CONTENT: &str = "/nodes/node-1/storage/backup-nfs/content";

fn nodes(f: &Fake, status: &[(&str, &str)]) {
    let nodes: Vec<Value> = status
        .iter()
        .map(|(node, status)| json!({"node": node, "status": status}))
        .collect();
    f.on("GET", "/nodes", json!(nodes));
}

fn archives(f: &Fake, path: &str, volids: &[&str]) {
    let rows: Vec<Value> = volids
        .iter()
        .map(|volid| json!({"volid": volid, "format": "vma.zst", "size": 1024}))
        .collect();
    f.on("GET", path, json!(rows));
}

#[tokio::test]
async fn an_archive_of_a_nephos_vm_is_deleted_through_the_node_that_holds_it() {
    let f = Fake::start().await;
    nodes(&f, &[("node-1", "online"), ("node-2", "online")]);
    archives(&f, CONTENT, &[]);
    archives(&f, "/nodes/node-2/storage/backup-nfs/content", &[VOLID]);
    f.on(
        "DELETE",
        &format!("/nodes/node-2/storage/backup-nfs/content/{VOLID}"),
        json!(UPID),
    );
    let upid = f
        .client()
        .delete_backup(STORAGE, VOLID, 10001)
        .await
        .unwrap()
        .expect("a task");
    assert_eq!(upid.as_str(), UPID);
    let mutations = f.mutations();
    assert_eq!(mutations.len(), 1);
    assert_eq!(mutations[0].method, reqwest::Method::DELETE);
}

#[tokio::test]
async fn an_archive_that_is_gone_on_every_online_node_is_not_an_error() {
    let f = Fake::start().await;
    nodes(&f, &[("node-1", "online")]);
    archives(
        &f,
        CONTENT,
        &["backup-nfs:backup/vzdump-qemu-10002-2024_01_01-010000.vma.zst"],
    );
    assert!(
        f.client()
            .delete_backup(STORAGE, VOLID, 10001)
            .await
            .unwrap()
            .is_none()
    );
    assert!(f.mutations().is_empty());
}

#[tokio::test]
async fn a_missing_archive_is_not_gone_while_a_node_cannot_be_asked() {
    // An offline node.
    let f = Fake::start().await;
    nodes(&f, &[("node-1", "online"), ("node-2", "offline")]);
    archives(&f, CONTENT, &[]);
    let error = f
        .client()
        .delete_backup(STORAGE, VOLID, 10001)
        .await
        .unwrap_err();
    assert!(matches!(error, Error::Config(_)), "{error:?}");

    // An online node whose content listing fails (the fake has no route for it).
    let f = Fake::start().await;
    nodes(&f, &[("node-1", "online"), ("node-2", "online")]);
    archives(&f, CONTENT, &[]);
    let error = f
        .client()
        .delete_backup(STORAGE, VOLID, 10001)
        .await
        .unwrap_err();
    assert!(matches!(error, Error::Config(_)), "{error:?}");
    assert!(f.mutations().is_empty());
}

#[tokio::test]
async fn anything_but_a_nephos_vzdump_archive_is_refused_before_a_request() {
    let f = Fake::start().await;
    let client = f.client();
    // A VMID below the Nephos range.
    let error = client
        .delete_backup(
            STORAGE,
            "backup-nfs:backup/vzdump-qemu-100-2024_01_01-010000.vma.zst",
            100,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(
            error,
            Error::Guard(GuardViolation::VmidOutOfRange { vmid: 100, .. })
        ),
        "{error:?}"
    );
    for (storage, volid, vmid) in [
        // The archive names another VMID than the record.
        (STORAGE, VOLID, 10002),
        // Another storage, other content directories, traversal, not a vzdump file.
        ("local", VOLID, 10001),
        (
            STORAGE,
            "backup-nfs:import/vzdump-qemu-10001-2024_01_01.vma.zst",
            10001,
        ),
        (STORAGE, "backup-nfs:iso/tools.iso", 10001),
        (
            STORAGE,
            "backup-nfs:backup/../iso/vzdump-qemu-10001-x.vma.zst",
            10001,
        ),
        (
            STORAGE,
            "backup-nfs:backup/sub/vzdump-qemu-10001-x.vma.zst",
            10001,
        ),
        (STORAGE, "backup-nfs:backup/notes-10001.txt", 10001),
        ("back/up", VOLID, 10001),
    ] {
        let error = client
            .delete_backup(storage, volid, vmid)
            .await
            .unwrap_err();
        assert!(matches!(error, Error::Config(_)), "{volid}: {error:?}");
    }
    assert!(f.requests().is_empty(), "{:?}", f.requests());
}
