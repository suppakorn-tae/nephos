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
    )
    .with_allowed_host("example.com");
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
async fn download_url_refuses_local_private_and_node_hosts() {
    let f = Fake::start().await;
    // Every one of these must be refused by the SSRF guard (IMG-07) before any
    // request leaves the process: loopback, link-local (the cloud-metadata
    // address), every RFC1918 / ULA range, `localhost`, and the node's own
    // name (which the guard matches before DNS).
    for url in [
        "http://127.0.0.1/x.qcow2",
        "http://[::1]/x.qcow2",
        "http://169.254.169.254/latest/meta-data",
        "http://10.0.0.5/x.qcow2",
        "http://192.168.1.10/x.qcow2",
        "http://172.16.0.3/x.qcow2",
        "http://[fd00::5]/x.qcow2",
        "http://localhost/x.qcow2",
        "http://node-1/x.qcow2",
    ] {
        let req = DownloadUrlRequest::new(
            "node-1",
            "backup-nfs",
            url,
            StorageContent::Import,
            "x.qcow2",
            sha256(),
        );
        assert!(
            matches!(f.client().download_url(&req).await, Err(Error::Config(_))),
            "must refuse {url}"
        );
    }
    assert!(f.requests().is_empty(), "guard must send nothing");
}

#[tokio::test]
async fn download_url_allowlist_exempts_a_trusted_private_mirror() {
    let f = Fake::start().await;
    f.on("GET", "/nodes/node-1/storage/backup-nfs/content", json!([]));
    f.on(
        "POST",
        "/nodes/node-1/storage/backup-nfs/download-url",
        json!(UPID),
    );
    // The same private address is refused without an allowlist entry…
    let refused = DownloadUrlRequest::new(
        "node-1",
        "backup-nfs",
        "http://10.0.0.5/x.qcow2",
        StorageContent::Import,
        "x.qcow2",
        sha256(),
    );
    assert!(matches!(
        f.client().download_url(&refused).await,
        Err(Error::Config(_))
    ));
    // …and accepted once an admin allowlists the host. The checksum is still
    // enforced.
    let ok = DownloadUrlRequest::new(
        "node-1",
        "backup-nfs",
        "http://10.0.0.5/x.qcow2",
        StorageContent::Import,
        "x.qcow2",
        sha256(),
    )
    .with_allowed_host("10.0.0.5");
    assert!(f.client().download_url(&ok).await.unwrap().is_some());
    let post = &f.mutations()[0];
    assert!(post.body.contains("url=http%3A%2F%2F10.0.0.5%2Fx.qcow2"));
    assert!(post.body.contains("checksum="));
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

    // a directory Nephos never writes (backups) is refused on its own storage
    let refused = c
        .delete_volume("node-1", "backup-nfs", "backup-nfs:backup/x.dump")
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

    // vztmpl is a Nephos-written directory (LXC templates, IMG-06): the guard
    // lets it through, and the missing volume is a no-op like any retry
    assert_eq!(
        c.delete_volume("node-1", "backup-nfs", "backup-nfs:vztmpl/gateway.tar.zst")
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
