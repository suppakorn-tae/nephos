//! Storage content, `download-url` import (IMG-06) and templates.

mod common;

use common::{Fake, UPID};
use pve_client::{
    Checksum, ChecksumAlgorithm, DownloadUrlRequest, Error, StorageContent, StorageVolume,
};
use serde_json::json;

fn sha256() -> Checksum {
    Checksum::new(ChecksumAlgorithm::Sha256, &"ab".repeat(32)).unwrap()
}

#[tokio::test]
async fn content_listing_filters_by_type() {
    let f = Fake::start().await;
    f.on(
        "GET",
        "/nodes/node-1/storage/backup-nfs/content",
        json!([
            {"volid": "backup-nfs:import/ubuntu.qcow2", "format": "qcow2", "size": 1024},
            {"volid": "backup-nfs:iso/tools.iso", "format": "iso", "vmid": 10001}
        ]),
    );
    let all: Vec<StorageVolume> = f
        .client()
        .storage_content("node-1", "backup-nfs", None)
        .await
        .unwrap();
    assert_eq!(all.len(), 2);
    assert_eq!(all[0].format.as_deref(), Some("qcow2"));
    assert_eq!(all[1].vmid, Some(10001));

    f.client()
        .storage_content("node-1", "backup-nfs", Some(StorageContent::Import))
        .await
        .unwrap();
    let requests = f.requests();
    let last = requests.last().unwrap();
    assert!(last.query.contains("content=import"), "{}", last.query);
}

#[tokio::test]
async fn download_url_sends_the_checksum_and_is_retry_safe() {
    let f = Fake::start().await;
    f.on("GET", "/nodes/node-1/storage/backup-nfs/content", json!([]));
    f.on(
        "POST",
        "/nodes/node-1/storage/backup-nfs/download-url",
        json!(UPID),
    );
    let req = DownloadUrlRequest::new(
        "node-1",
        "backup-nfs",
        "https://example.com/ubuntu-24.04.qcow2",
        StorageContent::Import,
        "ubuntu-24.04.qcow2",
        sha256(),
    );
    let upid = f
        .client()
        .download_url(&req)
        .await
        .unwrap()
        .expect("a task");
    assert_eq!(upid.as_str(), UPID);
    let post = &f.mutations()[0];
    for want in [
        "content=import",
        "filename=ubuntu-24.04.qcow2",
        "checksum-algorithm=sha256",
        "checksum=",
        "verify-certificates=1",
        "url=https%3A%2F%2Fexample.com%2Fubuntu-24.04.qcow2",
    ] {
        assert!(post.body.contains(want), "{}", post.body);
    }

    // the volume is there now: a retry does not download it again
    f.on(
        "GET",
        "/nodes/node-1/storage/backup-nfs/content",
        json!([{"volid": "backup-nfs:import/ubuntu-24.04.qcow2"}]),
    );
    assert_eq!(f.client().download_url(&req).await.unwrap(), None);
    assert_eq!(f.mutations().len(), 1);
}

#[tokio::test]
async fn download_url_refuses_before_any_request() {
    let f = Fake::start().await;
    let bad = DownloadUrlRequest::new(
        "node-1",
        "backup-nfs",
        "https://example.com/ubuntu.iso",
        StorageContent::Import,
        "ubuntu.iso",
        sha256(),
    );
    assert!(matches!(
        f.client().download_url(&bad).await,
        Err(Error::Config(_))
    ));
    let tls_off = DownloadUrlRequest::new(
        "node-1",
        "backup-nfs",
        "https://example.com/ubuntu.qcow2",
        StorageContent::Import,
        "ubuntu.qcow2",
        sha256(),
    )
    .without_tls_verify();
    assert!(!tls_off.verify_tls);
    assert!(f.requests().is_empty());
}

#[tokio::test]
async fn delete_volume_is_retry_safe_and_storage_bound() {
    let f = Fake::start().await;
    let volid = "backup-nfs:import/old.qcow2";
    f.on(
        "GET",
        "/nodes/node-1/storage/backup-nfs/content",
        json!([{"volid": volid}]),
    );
    f.on(
        "DELETE",
        &format!("/nodes/node-1/storage/backup-nfs/content/{volid}"),
        json!(UPID),
    );
    let c = f.client();
    assert!(
        c.delete_volume("node-1", "backup-nfs", volid)
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(f.mutations().len(), 1);

    // another storage's volume cannot be addressed through this one
    let refused = c
        .delete_volume("node-1", "backup-nfs", "local:iso/x.iso")
        .await;
    assert!(matches!(refused, Err(Error::Config(_))));
    assert_eq!(f.mutations().len(), 1);

    // already gone: no delete, a retry is a no-op
    f.on("GET", "/nodes/node-1/storage/backup-nfs/content", json!([]));
    assert_eq!(
        c.delete_volume("node-1", "backup-nfs", volid)
            .await
            .unwrap(),
        None
    );
    assert_eq!(f.mutations().len(), 1);
}

#[tokio::test]
async fn make_template_is_guarded_and_retry_safe() {
    let f = Fake::start().await;
    f.vm(10001, Some("nephos-managed"), false).pool(&[10001]);
    f.on("POST", "/nodes/node-1/qemu/10001/template", json!(UPID));
    let c = f.client();
    assert!(c.make_template(10001).await.unwrap().is_some());
    assert_eq!(f.mutations().len(), 1);

    // Proxmox now reports the template flag: a retry does nothing
    f.on(
        "GET",
        "/nodes/node-1/qemu/10001/config",
        json!({"tags": "nephos-managed", "template": 1}),
    );
    assert_eq!(c.make_template(10001).await.unwrap(), None);
    assert_eq!(f.mutations().len(), 1);

    // below the VMID floor nothing is sent, not even a read
    assert!(matches!(c.make_template(100).await, Err(Error::Guard(_))));
}
