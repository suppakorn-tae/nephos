//! Snapshot tests: list, create (with or without RAM), delete and rollback are
//! all guarded Nephos-only calls. A refused call sends no mutating request;
//! deleting a missing snapshot is a clean `Ok(None)`.

mod common;

use common::{Fake, UPID};
use pve_client::{CreateSnapshotRequest, Error, GuardViolation};
use serde_json::json;

const TAG: Option<&str> = Some("nephos-managed");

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

fn snap() -> CreateSnapshotRequest {
    CreateSnapshotRequest {
        snapname: "before-upgrade".into(),
        vmstate: None,
        description: Some("a clean disk state".into()),
    }
}

#[tokio::test]
async fn list_snapshots_returns_the_vms_snapshots() {
    let f = world().await;
    f.on(
        "GET",
        "/nodes/node-1/qemu/10001/snapshot",
        json!([
            {"name": "before-upgrade", "description": "a clean disk state", "vmstate": 0},
            {"name": "with-ram", "description": "memory included", "vmstate": 1},
        ]),
    );
    let snapshots = f.client().list_snapshots(10001).await.unwrap();
    assert_eq!(snapshots.len(), 2);
    assert_eq!(snapshots[0].name, "before-upgrade");
    assert_eq!(
        snapshots[0].description.as_deref(),
        Some("a clean disk state")
    );
    assert!(!snapshots[0].vmstate);
    assert_eq!(snapshots[1].name, "with-ram");
    assert!(snapshots[1].vmstate);
    let requests = f.requests();
    assert_eq!(requests.len(), 3); // pools + config + snapshot list
    assert!(f.mutations().is_empty());
}

#[tokio::test]
async fn list_snapshots_refuses_an_out_of_range_vmid() {
    let f = world().await;
    let e = f.client().list_snapshots(9999).await.unwrap_err();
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
async fn list_snapshots_refuses_a_vm_without_the_tag() {
    let f = world().await;
    let e = f.client().list_snapshots(10002).await.unwrap_err();
    let v = violation(e);
    assert!(matches!(v, GuardViolation::MissingTag { vmid: 10002, .. }));
    assert!(f.mutations().is_empty(), "{:?}", f.requests());
}

#[tokio::test]
async fn list_snapshots_refuses_a_vm_outside_the_pool() {
    let f = world().await;
    let e = f.client().list_snapshots(10003).await.unwrap_err();
    let v = violation(e);
    assert!(matches!(v, GuardViolation::NotInPool { vmid: 10003, .. }));
    assert!(f.mutations().is_empty(), "{:?}", f.requests());
}

#[tokio::test]
async fn create_snapshot_without_ram_sends_a_disk_only_snapshot() {
    let f = world().await;
    f.on("POST", "/nodes/node-1/qemu/10001/snapshot", json!(UPID));
    let c = f.client();
    let upid = c.create_snapshot(10001, &snap()).await.unwrap();
    assert_eq!(upid.as_str(), UPID);
    let mutations = f.mutations();
    assert_eq!(mutations.len(), 1);
    let post = &mutations[0];
    assert_eq!(post.method, reqwest::Method::POST);
    assert_eq!(post.path, "/nodes/node-1/qemu/10001/snapshot");
    assert!(
        post.body.contains("snapname=before-upgrade"),
        "{}",
        post.body
    );
    assert!(
        post.body.contains("description=a+clean+disk+state"),
        "{}",
        post.body
    );
    assert!(!post.body.contains("vmstate"), "{}", post.body);
}

#[tokio::test]
async fn create_snapshot_with_ram_includes_vmstate() {
    let f = world().await;
    f.on("POST", "/nodes/node-1/qemu/10001/snapshot", json!(UPID));
    let c = f.client();
    let mut req = snap();
    req.vmstate = Some(true);
    let upid = c.create_snapshot(10001, &req).await.unwrap();
    assert_eq!(upid.as_str(), UPID);
    let post = &f.mutations()[0];
    assert!(post.body.contains("vmstate=1"), "{}", post.body);
}

#[tokio::test]
async fn create_snapshot_without_ram_explicitly_sets_vmstate_zero() {
    let f = world().await;
    f.on("POST", "/nodes/node-1/qemu/10001/snapshot", json!(UPID));
    let c = f.client();
    let mut req = snap();
    req.vmstate = Some(false);
    c.create_snapshot(10001, &req).await.unwrap();
    let post = &f.mutations()[0];
    assert!(post.body.contains("vmstate=0"), "{}", post.body);
}

#[tokio::test]
async fn create_snapshot_refuses_an_out_of_range_vmid() {
    let f = world().await;
    let e = f.client().create_snapshot(9999, &snap()).await.unwrap_err();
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
async fn create_snapshot_refuses_a_vm_without_the_tag() {
    let f = world().await;
    let e = f
        .client()
        .create_snapshot(10002, &snap())
        .await
        .unwrap_err();
    let v = violation(e);
    assert!(matches!(v, GuardViolation::MissingTag { vmid: 10002, .. }));
    // reads may happen, but no mutating request
    assert!(f.mutations().is_empty(), "{:?}", f.requests());
}

#[tokio::test]
async fn create_snapshot_refuses_a_vm_outside_the_pool() {
    let f = world().await;
    let e = f
        .client()
        .create_snapshot(10003, &snap())
        .await
        .unwrap_err();
    let v = violation(e);
    assert!(matches!(v, GuardViolation::NotInPool { vmid: 10003, .. }));
    assert!(f.mutations().is_empty(), "{:?}", f.requests());
}

#[tokio::test]
async fn create_snapshot_refuses_an_invalid_snapname() {
    let f = world().await;
    let c = f.client();
    let before = f.requests().len();
    let mut bad = snap();
    bad.snapname = "../evil".into();
    let e = c.create_snapshot(10001, &bad).await.unwrap_err();
    assert!(matches!(e, Error::Config(_)), "{e:?}");
    assert_eq!(f.requests().len(), before);
    assert!(f.mutations().is_empty());
}

#[tokio::test]
async fn delete_snapshot_returns_the_task_upid() {
    let f = world().await;
    f.on(
        "DELETE",
        "/nodes/node-1/qemu/10001/snapshot/before-upgrade",
        json!(UPID),
    );
    let c = f.client();
    let upid = c
        .delete_snapshot(10001, "before-upgrade")
        .await
        .unwrap()
        .expect("a task");
    assert_eq!(upid.as_str(), UPID);
    let mutations = f.mutations();
    assert_eq!(mutations.len(), 1);
    let del = &mutations[0];
    assert_eq!(del.method, reqwest::Method::DELETE);
    assert_eq!(del.path, "/nodes/node-1/qemu/10001/snapshot/before-upgrade");
}

#[tokio::test]
async fn delete_snapshot_is_a_clean_none_when_already_gone() {
    let f = world().await;
    f.on_status(
        "DELETE",
        "/nodes/node-1/qemu/10001/snapshot/missing",
        404,
        json!({"message": "no such snapshot"}),
    );
    let c = f.client();
    assert_eq!(c.delete_snapshot(10001, "missing").await.unwrap(), None);
    // idempotent: the retry has the same clean result
    assert_eq!(c.delete_snapshot(10001, "missing").await.unwrap(), None);
    let mutations = f.mutations();
    assert_eq!(mutations.len(), 2);
    for del in &mutations {
        assert_eq!(del.method, reqwest::Method::DELETE);
    }
}

#[tokio::test]
async fn delete_snapshot_refuses_an_out_of_range_vmid() {
    let f = world().await;
    let e = f
        .client()
        .delete_snapshot(9999, "before-upgrade")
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
async fn delete_snapshot_refuses_a_vm_without_the_tag() {
    let f = world().await;
    let e = f
        .client()
        .delete_snapshot(10002, "before-upgrade")
        .await
        .unwrap_err();
    let v = violation(e);
    assert!(matches!(v, GuardViolation::MissingTag { vmid: 10002, .. }));
    assert!(f.mutations().is_empty(), "{:?}", f.requests());
}

#[tokio::test]
async fn delete_snapshot_refuses_a_vm_outside_the_pool() {
    let f = world().await;
    let e = f
        .client()
        .delete_snapshot(10003, "before-upgrade")
        .await
        .unwrap_err();
    let v = violation(e);
    assert!(matches!(v, GuardViolation::NotInPool { vmid: 10003, .. }));
    assert!(f.mutations().is_empty(), "{:?}", f.requests());
}

#[tokio::test]
async fn delete_snapshot_refuses_an_invalid_snapname() {
    let f = world().await;
    let c = f.client();
    let before = f.requests().len();
    let e = c.delete_snapshot(10001, "../evil").await.unwrap_err();
    assert!(matches!(e, Error::Config(_)), "{e:?}");
    assert_eq!(f.requests().len(), before);
    assert!(f.mutations().is_empty());
}

#[tokio::test]
async fn rollback_snapshot_returns_the_task_upid() {
    let f = world().await;
    f.on(
        "POST",
        "/nodes/node-1/qemu/10001/snapshot/before-upgrade/rollback",
        json!(UPID),
    );
    let c = f.client();
    let upid = c.rollback_snapshot(10001, "before-upgrade").await.unwrap();
    assert_eq!(upid.as_str(), UPID);
    let mutations = f.mutations();
    assert_eq!(mutations.len(), 1);
    let post = &mutations[0];
    assert_eq!(post.method, reqwest::Method::POST);
    assert_eq!(
        post.path,
        "/nodes/node-1/qemu/10001/snapshot/before-upgrade/rollback"
    );
}

#[tokio::test]
async fn rollback_snapshot_refuses_an_out_of_range_vmid() {
    let f = world().await;
    let e = f
        .client()
        .rollback_snapshot(9999, "before-upgrade")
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
async fn rollback_snapshot_refuses_a_vm_without_the_tag() {
    let f = world().await;
    let e = f
        .client()
        .rollback_snapshot(10002, "before-upgrade")
        .await
        .unwrap_err();
    let v = violation(e);
    assert!(matches!(v, GuardViolation::MissingTag { vmid: 10002, .. }));
    assert!(f.mutations().is_empty(), "{:?}", f.requests());
}

#[tokio::test]
async fn rollback_snapshot_refuses_a_vm_outside_the_pool() {
    let f = world().await;
    let e = f
        .client()
        .rollback_snapshot(10003, "before-upgrade")
        .await
        .unwrap_err();
    let v = violation(e);
    assert!(matches!(v, GuardViolation::NotInPool { vmid: 10003, .. }));
    assert!(f.mutations().is_empty(), "{:?}", f.requests());
}

#[tokio::test]
async fn rollback_snapshot_refuses_an_invalid_snapname() {
    let f = world().await;
    let c = f.client();
    let before = f.requests().len();
    let e = c.rollback_snapshot(10001, "../evil").await.unwrap_err();
    assert!(matches!(e, Error::Config(_)), "{e:?}");
    assert_eq!(f.requests().len(), before);
    assert!(f.mutations().is_empty());
}
