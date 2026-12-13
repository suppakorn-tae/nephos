//! Storage content, `download-url` import (IMG-06) and templates.

mod common;

use common::{Fake, UPID};
use pve_client::{
    Checksum, ChecksumAlgorithm, DownloadUrlRequest, Error, ProjectImage, ProjectImageTransfer,
    StorageContent, StorageVolume,
};
use serde_json::json;
use sha2::{Digest, Sha256};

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
        "https://203.0.113.10/ubuntu-24.04.qcow2",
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
        "url=https%3A%2F%2F203.0.113.10%2Fubuntu-24.04.qcow2",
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
async fn project_image_upload_sends_validated_bytes_without_a_source_url() {
    let f = Fake::start().await;
    let image = project_image();
    let task = "UPID:node-1:1:2:3:imgcopy::nephos@pve!panel:";
    f.on(
        "POST",
        "/nodes/node-1/storage/backup-nfs/upload",
        json!(task),
    );
    let upid = f
        .client()
        .upload_project_image(
            &image,
            "verified-image".into(),
            std::time::Duration::from_secs(1),
        )
        .await
        .unwrap();
    assert_eq!(upid.as_str(), task);
    let post = &f.mutations()[0];
    assert!(post.path.ends_with("/upload"));
    for field in [
        image.filename.as_str(),
        image.checksum.hex(),
        "sha256",
        "verified-image",
    ] {
        assert!(post.body.contains(field));
    }
    let algorithm = post.body.find("name=\"checksum-algorithm\"").unwrap();
    let checksum = post.body.find("name=\"checksum\"").unwrap();
    let file = post.body.find("name=\"filename\"").unwrap();
    assert!(algorithm < checksum && checksum < file);
    assert!(!post.body.contains("name=\"url\""));
}

#[tokio::test]
async fn project_transfer_checks_active_tasks_before_using_a_volume() {
    let f = Fake::start().await;
    let image = project_image();
    let directory = tempfile::tempdir().unwrap();
    let legacy = format!(
        "UPID:node-1:1:2:3:download:{}:nephos@pve!panel:",
        image.filename
    );
    let task_list = "/nodes/node-1/tasks?source=active&typefilter=download&limit=2147483647";
    f.on("GET", task_list, json!([{"upid": legacy}]));
    let client = f.client();
    assert!(matches!(
        client.project_image_transfer(&image, directory.path()).await.unwrap(),
        ProjectImageTransfer::Downloading(task) if task.as_str() == legacy
    ));

    f.on("GET", task_list, json!([]));
    f.on(
        "GET",
        "/nodes",
        json!([{"node": "node-2", "status": "online"}]),
    );
    let upload_list = "/nodes/node-2/tasks?source=active&typefilter=imgcopy&limit=2147483647";
    f.on(
        "GET",
        upload_list,
        json!([{"upid": "UPID:node-2:1:2:3:imgcopy::nephos@pve!panel:"}]),
    );
    assert_eq!(
        client
            .project_image_transfer(&image, directory.path())
            .await
            .unwrap(),
        ProjectImageTransfer::Copying
    );
    f.on("GET", upload_list, json!([]));
    f.on(
        "GET",
        "/nodes/node-1/storage/backup-nfs/content",
        json!([{"volid": image.volume_id()}]),
    );
    let file = directory.path().join(&image.filename);
    for invalid in [b"verified".as_slice(), b"corrupted-data"] {
        tokio::fs::write(&file, invalid).await.unwrap();
        assert_eq!(
            client
                .project_image_transfer(&image, directory.path())
                .await
                .unwrap(),
            ProjectImageTransfer::Missing
        );
    }
    tokio::fs::write(file, b"verified-image").await.unwrap();
    assert_eq!(
        client
            .project_image_transfer(&image, directory.path())
            .await
            .unwrap(),
        ProjectImageTransfer::Ready
    );
    assert!(f.mutations().is_empty());
}

fn project_image() -> ProjectImage {
    ProjectImage {
        node: "node-1".into(),
        storage: "backup-nfs".into(),
        filename: "nephos-019399d4-311c-743e-88ef-e2b18a14be9f.qcow2".into(),
        checksum: Checksum::new(
            ChecksumAlgorithm::Sha256,
            &hex::encode(Sha256::digest(b"verified-image")),
        )
        .unwrap(),
        size: 14,
    }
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
    // name (which the guard matches before DNS). The `::ffff:` and `::`
    // entries are the same addresses re-encoded as IPv4-mapped and
    // (deprecated) IPv4-compatible IPv6 literals — a re-encoding must not
    // dodge the guard.
    for url in [
        "http://127.0.0.1/x.qcow2",
        "http://[::1]/x.qcow2",
        "http://[::ffff:127.0.0.1]/x.qcow2",
        "http://[::127.0.0.1]/x.qcow2",
        "http://169.254.169.254/latest/meta-data",
        "http://[::ffff:a9fe:a9fe]/latest/meta-data",
        "http://[::a9fe:a9fe]/latest/meta-data",
        "http://10.0.0.5/x.qcow2",
        "http://[::ffff:10.0.0.5]/x.qcow2",
        "http://[::a00:5]/x.qcow2",
        "http://0.0.0.1/x.qcow2",
        "http://192.168.1.10/x.qcow2",
        "http://172.16.0.3/x.qcow2",
        "http://[fd00::5]/x.qcow2",
        "http://localhost/x.qcow2",
        "http://node-1/x.qcow2",
        "http://missing.invalid/x.qcow2",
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

    // the bare (bracket-free) form of an IPv6 literal matches too — that is
    // the form the refusal message prints
    let ok6 = DownloadUrlRequest::new(
        "node-1",
        "backup-nfs",
        "http://[::ffff:10.0.0.5]/x.qcow2",
        StorageContent::Import,
        "x.qcow2",
        sha256(),
    )
    .with_allowed_host("::ffff:a00:5");
    assert!(f.client().download_url(&ok6).await.unwrap().is_some());
}

#[tokio::test]
async fn allowlist_does_not_exempt_loopback_localhost_or_the_node() {
    let f = Fake::start().await;
    // The allowlist exempts the private ranges only: loopback (in either
    // encoding), link-local, `localhost` and the node's own name are refused
    // even when allowlisted, and an allowlisted name that does not resolve
    // is refused too (the node could not fetch it either way).
    // The allowlist is matched against the URL's host string, so the
    // IPv4-mapped cases allowlist the (compressed) IPv6 form — and are still
    // refused: loopback and link-local are never exempt.
    for (url, allowed) in [
        ("http://127.0.0.1/x.qcow2", "127.0.0.1"),
        ("http://[::ffff:127.0.0.1]/x.qcow2", "::ffff:7f00:1"),
        ("http://169.254.169.254/latest/meta-data", "169.254.169.254"),
        (
            "http://[::ffff:a9fe:a9fe]/latest/meta-data",
            "::ffff:a9fe:a9fe",
        ),
        ("http://localhost/x.qcow2", "localhost"),
        ("http://node-1/x.qcow2", "node-1"),
        ("http://missing.invalid/x.qcow2", "missing.invalid"),
    ] {
        let req = DownloadUrlRequest::new(
            "node-1",
            "backup-nfs",
            url,
            StorageContent::Import,
            "x.qcow2",
            sha256(),
        )
        .with_allowed_host(allowed);
        assert!(
            matches!(f.client().download_url(&req).await, Err(Error::Config(_))),
            "must refuse {url} even when {allowed} is allowlisted"
        );
    }
    assert!(f.requests().is_empty(), "guard must send nothing");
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

#[tokio::test]
async fn project_upload_checks_live_quorum_before_sending_bytes() {
    let f = Fake::start().await;
    let client = f.client().with_write_quorum();
    let image = project_image();
    let upload = || {
        client.upload_project_image(
            &image,
            "verified-image".into(),
            std::time::Duration::from_secs(1),
        )
    };
    f.on(
        "GET",
        "/cluster/status",
        json!([{"type": "cluster", "name": "example", "quorate": 0}]),
    );
    assert!(matches!(upload().await, Err(Error::ReadOnly)));
    assert!(f.mutations().is_empty());

    f.on(
        "GET",
        "/cluster/status",
        json!([{"type": "cluster", "name": "example", "quorate": 1}]),
    );
    f.on(
        "POST",
        "/nodes/node-1/storage/backup-nfs/upload",
        json!(UPID),
    );
    assert_eq!(upload().await.unwrap().as_str(), UPID);
    assert_eq!(f.mutations().len(), 1);
}
