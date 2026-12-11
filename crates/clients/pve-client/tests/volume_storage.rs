//! Mocked independent block disk allocation and deletion guards.
mod common;
use common::{Fake, UPID};
use serde_json::json;

const STATUS: &str = "/nodes/node-1/storage/local-lvm/status";
const CONTENT: &str = "/nodes/node-1/storage/local-lvm/content";
const VOLID: &str = "local-lvm:vm-10001-disk-0";

#[tokio::test]
async fn create_and_free_are_retry_safe() {
    let f = Fake::start().await;
    f.on("GET", STATUS, json!({"type":"lvmthin", "shared":0}));
    f.on("GET", CONTENT, json!([]));
    f.on("POST", CONTENT, json!(VOLID));
    let c = f.client();
    assert_eq!(
        c.create_volume_disk("node-1", "local-lvm", 10001, 10)
            .await
            .unwrap(),
        VOLID
    );
    let post = &f.mutations()[0];
    for part in [
        "vmid=10001",
        "filename=vm-10001-disk-0",
        "size=10G",
        "format=raw",
    ] {
        assert!(post.body.contains(part));
    }
    f.on(
        "GET",
        CONTENT,
        json!([{"volid":VOLID,"vmid":10001,"content":"images"}]),
    );
    assert_eq!(
        c.create_volume_disk("node-1", "local-lvm", 10001, 10)
            .await
            .unwrap(),
        VOLID
    );
    f.on("DELETE", &format!("{CONTENT}/{VOLID}"), json!(UPID));
    assert!(
        c.free_volume_disk("node-1", "local-lvm", 10001, VOLID)
            .await
            .unwrap()
            .is_some()
    );
    f.on("GET", CONTENT, json!([]));
    assert!(
        c.free_volume_disk("node-1", "local-lvm", 10001, VOLID)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(f.mutations().len(), 2);
}

#[tokio::test]
async fn refuses_mismatched_identity_before_any_request() {
    let f = Fake::start().await;
    for volid in [
        "other:vm-10001-disk-0",
        "local-lvm:vm-10002-disk-0",
        "local-lvm:vm-10001-disk-1",
    ] {
        assert!(
            f.client()
                .free_volume_disk("node-1", "local-lvm", 10001, volid)
                .await
                .is_err()
        );
        assert!(f.requests().is_empty());
    }
}

#[tokio::test]
async fn refuses_unverified_owner_and_shared_storage_without_mutation() {
    let f = Fake::start().await;
    f.on("GET", STATUS, json!({"type":"zfspool", "shared":0}));
    for volume in [
        json!({"volid":VOLID,"vmid":10002}),
        json!({"volid":VOLID}),
        json!({"volid":VOLID,"vmid":10001,"content":"backup"}),
    ] {
        f.on("GET", CONTENT, json!([volume]));
        assert!(
            f.client()
                .free_volume_disk("node-1", "local-lvm", 10001, VOLID)
                .await
                .is_err()
        );
        assert!(f.mutations().is_empty());
        assert!(
            f.client()
                .create_volume_disk("node-1", "local-lvm", 10001, 10)
                .await
                .is_err()
        );
        assert!(f.mutations().is_empty());
    }
    f.on("GET", STATUS, json!({"type":"zfspool", "shared":1}));
    assert!(
        f.client()
            .free_volume_disk("node-1", "local-lvm", 10001, VOLID)
            .await
            .is_err()
    );
    assert!(
        f.client()
            .create_volume_disk("node-1", "local-lvm", 10001, 10)
            .await
            .is_err()
    );
    assert!(f.mutations().is_empty());
}
