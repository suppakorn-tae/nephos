//! Backup job and backup tests: the pool job is read and updated, vzdump is
//! started for guarded Nephos VMs, backups are listed per storage, and a
//! restore only ever targets a fresh VMID in the Nephos range. A refused call
//! sends no mutating request.

mod common;

use common::{Fake, UPID};
use pve_client::{BackupJob, Error, GuardViolation, RestoreRequest, VzdumpNowRequest};
use serde_json::json;

const TAG: Option<&str> = Some("nephos-managed");
const STORAGE: &str = "backup-nfs";
const NODE: &str = "node-1";

fn nephos_job() -> BackupJob {
    BackupJob {
        id: "nephos-weekly".into(),
        pool: Some("nephos".into()),
        storage: Some(STORAGE.into()),
        schedule: Some("0 1 * * 1".into()),
        retention: Some("2".into()),
        enabled: true,
        comment: Some("Nephos pool backups".into()),
    }
}

/// 10001 and 10004 are Nephos VMs on node-1. 10002 is in the pool without the
/// tag, 10003 is tagged but outside the pool, 100 is tagged and in the pool
/// but its ID is out of range.
async fn world() -> Fake {
    let f = Fake::start().await;
    f.vm(10001, TAG, true)
        .vm(10004, TAG, false)
        .vm(10002, Some("web"), true)
        .vm(10003, TAG, true)
        .vm(100, TAG, true)
        .pool(&[10001, 10004, 10002, 100]);
    f
}

fn violation(e: Error) -> GuardViolation {
    match e {
        Error::Guard(v) => v,
        other => panic!("expected a guard refusal, got {other:?}"),
    }
}

#[tokio::test]
async fn backup_job_returns_only_the_nephos_pool_job() {
    let f = Fake::start().await;
    f.on(
        "GET",
        "/cluster/backup",
        json!([
            {"id": "other", "pool": "other", "storage": "local", "schedule": "0 2 * * *", "enabled": true},
            {
                "id": "nephos-weekly", "pool": "nephos", "storage": "backup-nfs",
                "schedule": "0 1 * * 1", "retention": "2", "enabled": true,
                "comment": "Nephos pool backups"
            },
        ]),
    );
    let job = f
        .client()
        .backup_job()
        .await
        .unwrap()
        .expect("the nephos job");
    assert_eq!(job.id, "nephos-weekly");
    assert_eq!(job.pool.as_deref(), Some("nephos"));
    assert_eq!(job.storage.as_deref(), Some("backup-nfs"));
    assert_eq!(job.schedule.as_deref(), Some("0 1 * * 1"));
    assert_eq!(job.retention.as_deref(), Some("2"));
    assert!(job.enabled);
    assert_eq!(job.comment.as_deref(), Some("Nephos pool backups"));
    let requests = f.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, reqwest::Method::GET);
    assert!(f.mutations().is_empty());
}

#[tokio::test]
async fn backup_job_none_when_no_nephos_job() {
    let f = Fake::start().await;
    f.on(
        "GET",
        "/cluster/backup",
        json!([
            {"id": "other", "pool": "other", "storage": "local", "enabled": true},
            {"id": "another", "pool": "also-other", "enabled": false},
        ]),
    );
    assert_eq!(f.client().backup_job().await.unwrap(), None);
    assert!(f.mutations().is_empty());
}

#[tokio::test]
async fn update_backup_job_refuses_a_foreign_pool() {
    let f = Fake::start().await;
    let mut job = nephos_job();
    job.pool = Some("other".into());
    let e = f.client().update_backup_job(&job).await.unwrap_err();
    assert!(
        matches!(e, Error::Config(_)),
        "expected a config refusal, got {e:?}"
    );
    // refused before anything is sent
    assert!(f.requests().is_empty());
    assert!(f.mutations().is_empty());
}

#[tokio::test]
async fn update_backup_job_updates_the_nephos_pool_job() {
    let f = Fake::start().await;
    f.on("PUT", "/cluster/backup/nephos-weekly", json!({"ok": true}));
    let job = nephos_job();
    assert!(f.client().update_backup_job(&job).await.is_ok());
    let mutations = f.mutations();
    assert_eq!(mutations.len(), 1);
    let put = &mutations[0];
    assert_eq!(put.method, reqwest::Method::PUT);
    assert_eq!(put.path, "/cluster/backup/nephos-weekly");
    for want in [
        "pool=nephos",
        "storage=backup-nfs",
        "schedule=",
        "retention=2",
        "enabled=1",
        "comment=",
    ] {
        assert!(put.body.contains(want), "{}", put.body);
    }
}

#[tokio::test]
async fn vzdump_now_refuses_an_out_of_range_vmid() {
    let f = world().await;
    let e = f
        .client()
        .vzdump_now(
            9999,
            &VzdumpNowRequest {
                storage: STORAGE.into(),
                mode: None,
            },
        )
        .await
        .unwrap_err();
    let v = violation(e);
    assert!(matches!(
        v,
        GuardViolation::VmidOutOfRange { vmid: 9999, .. }
    ));
    // the range check needs no read at all
    assert!(f.requests().is_empty());
    assert!(f.mutations().is_empty());
}

#[tokio::test]
async fn vzdump_now_refuses_a_vm_without_the_tag() {
    let f = world().await;
    let e = f
        .client()
        .vzdump_now(
            10002,
            &VzdumpNowRequest {
                storage: STORAGE.into(),
                mode: None,
            },
        )
        .await
        .unwrap_err();
    let v = violation(e);
    assert!(matches!(v, GuardViolation::MissingTag { vmid: 10002, .. }));
    assert!(f.mutations().is_empty(), "{:?}", f.requests());
}

#[tokio::test]
async fn vzdump_now_refuses_a_vm_outside_the_pool() {
    let f = world().await;
    let e = f
        .client()
        .vzdump_now(
            10003,
            &VzdumpNowRequest {
                storage: STORAGE.into(),
                mode: None,
            },
        )
        .await
        .unwrap_err();
    let v = violation(e);
    assert!(matches!(v, GuardViolation::NotInPool { vmid: 10003, .. }));
    assert!(f.mutations().is_empty(), "{:?}", f.requests());
}

#[tokio::test]
async fn vzdump_now_starts_a_backup_for_a_nephos_vm() {
    let f = world().await;
    f.on("POST", "/nodes/node-1/qemu/10001/vzdump", json!(UPID));
    let c = f.client();
    let upid = c
        .vzdump_now(
            10001,
            &VzdumpNowRequest {
                storage: STORAGE.into(),
                mode: Some("snapshot".into()),
            },
        )
        .await
        .unwrap();
    assert_eq!(upid.as_str(), UPID);
    let mutations = f.mutations();
    assert_eq!(mutations.len(), 1);
    let post = &mutations[0];
    assert_eq!(post.method, reqwest::Method::POST);
    assert_eq!(post.path, "/nodes/node-1/qemu/10001/vzdump");
    assert!(post.body.contains("storage=backup-nfs"), "{}", post.body);
    assert!(post.body.contains("mode=snapshot"), "{}", post.body);
}

#[tokio::test]
async fn list_backups_filters_to_nephos_range_vms() {
    let f = Fake::start().await;
    f.on(
        "GET",
        "/nodes/node-1/storage/backup-nfs/content",
        json!([
            {"volid": "backup-nfs:backup/vzdump-qemu-10001-2024_01_01-010000.vma.zst", "size": 1024, "format": "vma.zst"},
            {"volid": "backup-nfs:backup/vzdump-qemu-9999-2024_01_01-010000.vma.zst", "size": 512, "format": "vma.zst"},
            {"volid": "backup-nfs:backup/vzdump-lxc-10002-2024_01_01-010000.vma.zst", "size": 2048, "format": "vma.zst"},
            {"volid": "backup-nfs:iso/tools.iso", "size": 123, "format": "iso"},
        ]),
    );
    let backups = f.client().list_backups(NODE, STORAGE).await.unwrap();
    let vmids: Vec<u32> = backups.iter().map(|b| b.vmid).collect();
    assert_eq!(vmids, [10001, 10002]);
    assert_eq!(
        backups[0].volid,
        "backup-nfs:backup/vzdump-qemu-10001-2024_01_01-010000.vma.zst"
    );
    assert_eq!(backups[0].size, Some(1024));
    assert_eq!(backups[0].format.as_deref(), Some("vma.zst"));
    assert_eq!(backups[1].vmid, 10002);
    let requests = f.requests();
    assert_eq!(requests.len(), 1);
    assert!(
        requests[0].query.contains("content=backup"),
        "{}",
        requests[0].query
    );
    assert!(f.mutations().is_empty());
}

#[tokio::test]
async fn restore_backup_refuses_an_out_of_range_vmid() {
    let f = Fake::start().await;
    let e = f
        .client()
        .restore_backup(
            NODE,
            9999,
            &RestoreRequest {
                storage: STORAGE.into(),
                file: "backup/vzdump-qemu-10001-2024_01_01-010000.vma.zst".into(),
                bwlimit: None,
                format: None,
                ifdown: false,
            },
        )
        .await
        .unwrap_err();
    let v = violation(e);
    assert!(matches!(
        v,
        GuardViolation::VmidOutOfRange { vmid: 9999, .. }
    ));
    assert!(f.requests().is_empty());
    assert!(f.mutations().is_empty());
}

#[tokio::test]
async fn restore_backup_refuses_an_existing_vmid() {
    let f = world().await;
    let e = f
        .client()
        .restore_backup(
            NODE,
            10001,
            &RestoreRequest {
                storage: STORAGE.into(),
                file: "backup/vzdump-qemu-10001-2024_01_01-010000.vma.zst".into(),
                bwlimit: None,
                format: None,
                ifdown: false,
            },
        )
        .await
        .unwrap_err();
    assert!(
        matches!(e, Error::Config(_)),
        "expected a config refusal, got {e:?}"
    );
    assert!(f.mutations().is_empty(), "{:?}", f.requests());
}

#[tokio::test]
async fn restore_backup_restores_into_a_fresh_in_range_vmid() {
    let f = world().await;
    f.on("POST", "/nodes/node-1/qemu/10050/restore", json!(UPID));
    let c = f.client();
    let upid = c
        .restore_backup(
            NODE,
            10050,
            &RestoreRequest {
                storage: STORAGE.into(),
                file: "backup/vzdump-qemu-10001-2024_01_01-010000.vma.zst".into(),
                bwlimit: Some(1000),
                format: Some("qcow2".into()),
                ifdown: false,
            },
        )
        .await
        .unwrap();
    assert_eq!(upid.as_str(), UPID);
    let mutations = f.mutations();
    assert_eq!(mutations.len(), 1);
    let post = &mutations[0];
    assert_eq!(post.method, reqwest::Method::POST);
    assert_eq!(post.path, "/nodes/node-1/qemu/10050/restore");
    for want in [
        "storage=backup-nfs",
        "file=backup%2Fvzdump-qemu-10001-2024_01_01-010000.vma.zst",
        "bwlimit=1000",
        "format=qcow2",
        "ifdown=0",
    ] {
        assert!(post.body.contains(want), "{}", post.body);
    }
}
