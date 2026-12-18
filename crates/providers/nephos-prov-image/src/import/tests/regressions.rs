//! Regression coverage for validated image bytes and resumable import checkpoints.

use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

use axum::{Json, Router, http::StatusCode, routing::get};
use serde_json::json;
use tokio::sync::Notify;

use super::*;
use crate::testutil::mock_pve;

#[tokio::test]
async fn qcow2_keeps_active_copied_flags_consistent_with_refcounts() {
    let mut image = qcow2_with_data();
    image[2048] = 0;
    assert_invalid("qcow2", image.clone()).await;

    // Both data references point to the same allocated cluster.
    let shared = 2560_u64.to_be_bytes();
    image[2056..2064].copy_from_slice(&shared);
    image[1035] = 2;
    format::validate("qcow2", Cursor::new(&image))
        .await
        .unwrap();
    image[2048] = 0x80;
    assert_invalid("qcow2", image).await;
}

#[tokio::test]
async fn qcow2_requires_the_supported_compression_type_and_feature_bit_to_agree() {
    let mut image = qcow2_fixture();
    image[7] = 3;
    image[79] = 8;
    image[99] = 4;
    image[103] = 104;
    assert_invalid("qcow2", image).await;

    image[103] = 112;
    image[104] = 1;
    format::validate("qcow2", Cursor::new(image)).await.unwrap();
    image[104] = 2;
    assert_invalid("qcow2", image).await;
    image[79] = 0;
    image[104] = 1;
    assert_invalid("qcow2", image).await;
    image[104] = 0;
    format::validate("qcow2", Cursor::new(image)).await.unwrap();
}

#[tokio::test]
async fn vmdk_requires_an_intact_zlib_grain_of_the_declared_size() {
    use flate2::{Compression, write::ZlibEncoder};
    use std::io::Write;
    let vmdk = |size: usize, corrupt: bool| {
        let mut disk = stream_optimized_disk();
        disk.resize(129 * 512, 0);
        for table in [22, 27] {
            disk[table * 512..table * 512 + 4].copy_from_slice(&128_u32.to_le_bytes());
        }
        let grain = &mut disk[128 * 512..];
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(&vec![0; size]).unwrap();
        let mut data = encoder.finish().unwrap();
        if corrupt {
            let checksum = data.last_mut().unwrap();
            *checksum ^= 1;
        }
        grain[8..12].copy_from_slice(&(data.len() as u32).to_le_bytes());
        grain[12..12 + data.len()].copy_from_slice(&data);
        let descriptor = vmdk_descriptor().replace("65536", &disk.len().to_string());
        tar_fixture(&[("image.ovf", descriptor.as_bytes()), ("root.vmdk", &disk)])
    };
    format::validate("ova", Cursor::new(vmdk(65536, false)))
        .await
        .unwrap();
    assert_invalid("ova", vmdk(65536, true)).await;
    assert_invalid("ova", vmdk(65024, false)).await;
}

#[tokio::test]
async fn ova_rejects_disk_filename_with_tilde_even_when_the_member_matches() {
    let descriptor = DESCRIPTOR.replace("root.raw", "root~disk.raw");
    assert_invalid(
        "ova",
        tar_fixture(&[
            ("image.ovf", descriptor.as_bytes()),
            ("root~disk.raw", &raw_disk()),
        ]),
    )
    .await;
}

async fn assert_invalid(extension: &str, bytes: impl AsRef<[u8]>) {
    assert!(matches!(
        format::validate(extension, Cursor::new(bytes.as_ref())).await,
        Err(Error::InvalidSource)
    ));
}

#[tokio::test]
async fn missing_pinned_transfer_and_permanent_origin_error_settle_once() {
    let Some((_test, db)) = fresh_db().await else {
        return;
    };
    let pool = db.pool();
    let build = seed_project_build(pool, None).await;
    sqlx::query(
        "update image_builds set import_download_node = 'node-1', import_download_storage = 'nas',
         size_bytes = 1024 where id = $1",
    )
    .bind(build)
    .execute(pool)
    .await
    .unwrap();

    let origin = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut source = Source::parse(
        "https://example.com/disk.raw",
        &sha256(&raw_disk()),
        &Url::parse("https://example.com").unwrap(),
    )
    .unwrap();
    source.url = Url::parse(&format!("http://{}/disk.raw", origin.local_addr().unwrap())).unwrap();
    tokio::spawn(async move {
        axum::serve(
            origin,
            Router::new().route("/disk.raw", get(async || StatusCode::NOT_FOUND)),
        )
        .await
        .unwrap()
    });

    let images = Fake::default();
    let directory = tempfile::tempdir().unwrap();
    let error = download_source(pool, &images, build, &source, "nas", Some(directory.path()))
        .await
        .unwrap_err();
    let mut tx = pool.begin().await.unwrap();
    settle_error(&mut tx, build, error).await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(
        images.state(|s| (s.project_transfer_checks, s.downloads)),
        (2, 0)
    );
    let result: (String, Option<String>, Option<String>) = sqlx::query_as(
        "select test_result::text, import_download_node, import_download_storage from image_builds where id = $1"
    ).bind(build).fetch_one(pool).await.unwrap();
    assert_eq!(result, ("failed".into(), None, None));
    assert!(
        mark_failed(&mut pool.acquire().await.unwrap(), build)
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn template_create_and_conversion_timeouts_leave_the_build_pending() {
    let Some((_test, db)) = fresh_db().await else {
        return;
    };
    let pool = db.pool();
    let build = seed_project_build(pool, Some("nas:import/disk.raw")).await;
    let images = Fake::default();
    let vms = passing_test_boot();
    let config = fast_config();
    let shared = SharedStorage {
        node: "example-online".into(),
        storage: "nas".into(),
        vmid_min: nephos_ipam::DEFAULT_VMID_MIN,
        task_timeout: Duration::from_secs(1),
    };
    for operation in ["qmcreate", "qmtemplate"] {
        images.state(|s| s.hold_template_task = Some(operation));
        let error = test_template(pool, &images, &vms, &shared, config.clone(), build)
            .await
            .unwrap_err();
        let mut tx = pool.begin().await.unwrap();
        let Err(Error::Download(DownloadError::Pve(PveError::TaskTimeout { upid, .. }))) =
            settle_error(&mut tx, build, error).await
        else {
            panic!("template task should remain pending");
        };
        assert!(upid.contains(operation));
        tx.commit().await.unwrap();
        assert_eq!(build_label(pool, build).await, "pending");
    }
    images.state(|s| s.hold_template_task = None);
    test_template(pool, &images, &vms, &shared, config, build)
        .await
        .unwrap();
    assert_eq!(images.state(|s| s.creates), 1);
    assert_eq!(build_label(pool, build).await, "full");
}

#[tokio::test]
async fn quorum_pause_before_clone_submission_releases_the_unused_checkpoint() {
    let Some((_test, db)) = fresh_db().await else {
        return;
    };
    let pool = db.pool();
    let build = seed_project_build(pool, Some("nas:import/disk.raw")).await;
    let images = Fake::default();
    let shared = SharedStorage {
        node: "example-online".into(),
        storage: "nas".into(),
        vmid_min: nephos_ipam::DEFAULT_VMID_MIN,
        task_timeout: Duration::from_secs(1),
    };
    let error = test_template(
        pool,
        &images,
        &crate::testboot::tests::read_only_test_boot(),
        &shared,
        fast_config(),
        build,
    )
    .await
    .unwrap_err();
    let mut tx = pool.begin().await.unwrap();
    assert!(matches!(
        settle_error(&mut tx, build, error).await,
        Err(Error::ReadOnly)
    ));
    tx.commit().await.unwrap();
    let cleared: bool = sqlx::query_scalar(
        "select import_test_vmid is null and import_test_started_at is null
         and test_result = 'pending' from image_builds where id = $1",
    )
    .bind(build)
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(cleared);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("select count(*) from vmids")
            .fetch_one(pool)
            .await
            .unwrap(),
        1
    );
    test_template(
        pool,
        &images,
        &passing_test_boot(),
        &shared,
        fast_config(),
        build,
    )
    .await
    .unwrap();
    assert_eq!(build_label(pool, build).await, "full");
}

#[tokio::test]
async fn quorum_loss_after_clone_resumes_the_test_on_the_reserved_clone() {
    let Some((_test, db)) = fresh_db().await else {
        return;
    };
    let pool = db.pool();
    let build = seed_project_build(pool, Some("nas:import/disk.raw")).await;
    let images = Fake::default();
    let vms = crate::testboot::tests::paused_after_clone();
    let config = fast_config();
    let shared = SharedStorage {
        node: "example-online".into(),
        storage: "nas".into(),
        vmid_min: config.vmid_min,
        task_timeout: config.task_timeout,
    };
    let error = test_template(pool, &images, &vms, &shared, config.clone(), build)
        .await
        .unwrap_err();
    assert!(matches!(
        settle_error(&mut pool.acquire().await.unwrap(), build, error).await,
        Err(Error::ReadOnly)
    ));
    let vmid: i32 = sqlx::query_scalar(
        "select import_test_vmid from image_builds where id = $1 and test_result = 'pending'",
    )
    .bind(build)
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(vms.clone_started() && !vms.clone_deleted());

    vms.restore_quorum();
    assert!(resume_test_boot(pool, &vms, &config, build).await.unwrap());
    assert_eq!(build_label(pool, build).await, "full");
    assert!(vms.clone_deleted());
    let calls = vms.calls();
    assert_eq!(calls.iter().filter(|c| c.starts_with("clone ")).count(), 1);
    assert!(calls.contains(&format!("start {vmid}")));
    assert!(!resume_test_boot(pool, &vms, &config, build).await.unwrap());
    assert_eq!(vms.calls(), calls);
    assert!(
        !sqlx::query_scalar::<_, bool>("select exists (select 1 from vmids where vmid = $1)")
            .bind(vmid)
            .fetch_one(pool)
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn quorum_refusing_the_start_boot_keeps_the_clone_and_reaches_full() {
    let Some((_test, db)) = fresh_db().await else {
        return;
    };
    let pool = db.pool();
    let build = seed_project_build(pool, Some("nas:import/disk.raw")).await;
    let images = Fake::default();
    let vms = crate::testboot::tests::start_refused_test_boot();
    let config = fast_config();
    let shared = SharedStorage {
        node: "example-online".into(),
        storage: "nas".into(),
        vmid_min: config.vmid_min,
        task_timeout: config.task_timeout,
    };
    // The clone lands, then Proxmox itself refuses the start request:
    // quorum was lost after the client's precheck had passed.
    let error = test_template(pool, &images, &vms, &shared, config.clone(), build)
        .await
        .unwrap_err();
    let mut tx = pool.begin().await.unwrap();
    assert!(matches!(
        settle_error(&mut tx, build, error).await,
        Err(Error::TestBoot(_))
    ));
    tx.commit().await.unwrap();
    let vmid: i32 = sqlx::query_scalar(
        "select import_test_vmid from image_builds where id = $1 and test_result = 'pending'",
    )
    .bind(build)
    .fetch_one(pool)
    .await
    .unwrap();
    // The build is not failed and the verified clone survives the refusal.
    assert_eq!(build_label(pool, build).await, "pending");
    assert!(vms.clone_started() && !vms.clone_deleted());

    // Quorum returns; the next run boots the clone that is still there.
    vms.restore_quorum();
    // Age the checkpoint: had the clone been deleted, this run would have
    // settled the build as failed without a boot ever completing.
    sqlx::query(
        "update image_builds set import_test_started_at = now() - interval '5 minutes'
         where id = $1",
    )
    .bind(build)
    .execute(pool)
    .await
    .unwrap();
    assert!(resume_test_boot(pool, &vms, &config, build).await.unwrap());
    assert_eq!(build_label(pool, build).await, "full");
    assert!(vms.clone_deleted());
    let calls = vms.calls();
    assert_eq!(
        calls.iter().filter(|c| c.starts_with("clone ")).count(),
        1,
        "the surviving clone is booted, not cloned again"
    );
    assert!(calls.contains(&format!("start {vmid}")));
    assert!(
        !sqlx::query_scalar::<_, bool>("select exists (select 1 from vmids where vmid = $1)")
            .bind(vmid)
            .fetch_one(pool)
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn non_quorum_refusals_of_the_start_boot_clean_up_and_settle_failed() {
    let Some((_test, db)) = fresh_db().await else {
        return;
    };
    let pool = db.pool();
    let build = seed_project_build(pool, Some("nas:import/disk.raw")).await;
    let images = Fake::default();
    let vms = crate::testboot::tests::plain_api_refusal_test_boot();
    let config = fast_config();
    let shared = SharedStorage {
        node: "example-online".into(),
        storage: "nas".into(),
        vmid_min: config.vmid_min,
        task_timeout: config.task_timeout,
    };
    // Proxmox refuses the start for a plain API error: a permanent failure,
    // not a quorum pause, so nothing keeps the clone for a retry.
    let error = test_template(pool, &images, &vms, &shared, config.clone(), build)
        .await
        .unwrap_err();
    let mut tx = pool.begin().await.unwrap();
    assert!(matches!(
        settle_error(&mut tx, build, error).await,
        Err(Error::TestBoot(_))
    ));
    tx.commit().await.unwrap();
    let vmid: i32 = sqlx::query_scalar(
        "select import_test_vmid from image_builds where id = $1 and test_result = 'pending'",
    )
    .bind(build)
    .fetch_one(pool)
    .await
    .unwrap();
    let calls = vms.calls();
    assert!(calls.contains(&format!("start {vmid}")));
    assert!(vms.clone_deleted());
    assert_eq!(build_label(pool, build).await, "pending");

    // The next run finds no clone and a settled submission: the build fails
    // instead of being retried for ever.
    sqlx::query(
        "update image_builds set import_test_started_at = now() - interval '5 minutes'
         where id = $1",
    )
    .bind(build)
    .execute(pool)
    .await
    .unwrap();
    assert!(matches!(
        resume_test_boot(pool, &vms, &config, build).await,
        Err(Error::InterruptedTestBoot)
    ));
    assert_eq!(build_label(pool, build).await, "failed");
    assert!(
        !sqlx::query_scalar::<_, bool>("select exists (select 1 from vmids where vmid = $1)")
            .bind(vmid)
            .fetch_one(pool)
            .await
            .unwrap()
    );

    // A 500 that is not a quorum refusal still cleans up: the message
    // signature, not the status, decides what is kept. The project is
    // already seeded, so this build goes under the same release.
    let other: Uuid = sqlx::query_scalar(
        "insert into image_builds (release_id, serial, reason, nas_volid, import_url)
         select release_id, '2', 'manual', $1, 'https://example.com/image.qcow2'
         from image_builds where id = $2 returning id",
    )
    .bind(Some("nas:import/disk-2.raw"))
    .bind(build)
    .fetch_one(pool)
    .await
    .unwrap();
    let server_error = crate::testboot::tests::server_error_test_boot();
    let error = test_template(pool, &images, &server_error, &shared, config.clone(), other)
        .await
        .unwrap_err();
    assert!(matches!(error, Error::TestBoot(_)));
    let other_vmid: i32 = sqlx::query_scalar(
        "select import_test_vmid from image_builds where id = $1 and test_result = 'pending'",
    )
    .bind(other)
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(
        server_error
            .calls()
            .contains(&format!("start {other_vmid}"))
    );
    assert!(server_error.clone_deleted());
}

#[tokio::test]
async fn offline_and_maintenance_hosts_are_skipped_for_project_imports() {
    let Some((_test, db)) = fresh_db().await else {
        return;
    };
    let pool = db.pool();
    seed_hosts(pool).await;
    let images = Fake::default();
    images.state(|s| {
        s.online_nodes = Some(vec!["example-maintenance".into(), "example-online".into()])
    });
    assert_eq!(
        eligible_node(pool, &images, "nas", None).await.unwrap(),
        "example-online"
    );
    images.state(|s| s.online_nodes = Some(vec!["example-maintenance".into()]));
    assert!(matches!(
        eligible_node(pool, &images, "nas", None).await,
        Err(Error::NoStorage)
    ));
}

#[tokio::test]
async fn verified_transfer_repins_before_creating_on_an_eligible_host() {
    let Some((_test, db)) = fresh_db().await else {
        return;
    };
    let pool = db.pool();
    seed_hosts(pool).await;
    let directory = tempfile::tempdir().unwrap();
    let build = seed_downloaded(pool, directory.path()).await;
    sqlx::query("update image_builds set nas_volid = null, import_download_node = 'example-maintenance' where id = $1")
        .bind(build).execute(pool).await.unwrap();

    let eligible_creates = Arc::new(AtomicUsize::new(0));
    let writes = eligible_creates.clone();
    let pve = mock_pve(Router::new()
        .route("/api2/json/nodes", get(async || Json(json!({"data": [
            {"node": "example-maintenance", "status": "online"},
            {"node": "example-online", "status": "online"}
        ]}))))
        .route("/api2/json/nodes/{node}/tasks", get(async || Json(json!({"data": []}))))
        .route("/api2/json/nodes/{node}/storage/nas/content", get(async move || {
            Json(json!({"data": [{"volid": format!("nas:import/nephos-{build}.qcow2"), "content": "import", "size": 2048}]}))
        }))
        .route("/api2/json/pools/nephos", get(async || Json(json!({"data": {"members": []}}))))
        .route("/api2/json/cluster/status", get(async || Json(json!({"data": [{"type": "cluster", "name": "example", "quorate": 1}]}))))
        .route("/api2/json/nodes/example-online/qemu", axum::routing::post(move || async move {
            writes.fetch_add(1, Ordering::SeqCst);
            StatusCode::GATEWAY_TIMEOUT
        })))
        .await;
    let worker = test_worker(pve, directory.path());
    for attempt in 1..=2 {
        assert!(matches!(
            worker.run(pool, build).await,
            Err(Error::Download(DownloadError::Pve(PveError::Api {
                status: 504,
                ..
            })))
        ));
        assert_eq!(eligible_creates.load(Ordering::SeqCst), attempt);
        let checkpoint: (String, String, String) = sqlx::query_as(
            "select import_download_node, nas_volid, test_result::text from image_builds where id = $1"
        ).bind(build).fetch_one(pool).await.unwrap();
        assert_eq!(
            checkpoint,
            (
                "example-online".into(),
                format!("nas:import/nephos-{build}.qcow2"),
                "pending".into()
            )
        );
    }
}

#[tokio::test]
async fn changed_origin_waits_for_transfer_recovery_and_settles_a_missing_transfer_once() {
    let Some((_test, db)) = fresh_db().await else {
        return;
    };
    let pool = db.pool();
    let directory = tempfile::tempdir().unwrap();
    let build = seed_downloaded(pool, directory.path()).await;
    sqlx::query("update image_builds set nas_volid = null where id = $1")
        .bind(build)
        .execute(pool)
        .await
        .unwrap();
    tokio::fs::remove_file(directory.path().join(format!("nephos-{build}.qcow2")))
        .await
        .unwrap();

    let copying = Arc::new(AtomicBool::new(true));
    let active = copying.clone();
    let pve = mock_pve(Router::new()
        .route("/api2/json/nodes", get(async || Json(json!({"data": [{"node": "example-online", "status": "online"}]}))))
        .route("/api2/json/nodes/example-online/tasks", get(move |axum::extract::Query(query): axum::extract::Query<std::collections::HashMap<String, String>>| async move {
            let tasks = if active.load(Ordering::SeqCst) && query["typefilter"] == "imgcopy" {
                json!([{"upid": "UPID:example-online:0003A2F1:00F4B5C2:6750A1B3:imgcopy::nephos@pve!test:"}])
            } else {
                json!([])
            };
            Json(json!({"data": tasks}))
        }))
        .route("/api2/json/nodes/example-online/storage/nas/content", get(async || Json(json!({"data": []})))))
        .await;
    let mut worker = test_worker(pve, directory.path());
    worker.origin = Some(Url::parse("https://other.example.com").unwrap());
    assert!(matches!(
        worker.run(pool, build).await,
        Err(Error::CopyPending)
    ));
    assert_eq!(build_label(pool, build).await, "pending");

    copying.store(false, Ordering::SeqCst);
    let receipt = || {
        sqlx::query_scalar::<_, String>(
            "select tested_at::text from image_builds where id = $1 and test_result = 'failed'
         and import_download_node is null and import_download_storage is null",
        )
        .bind(build)
        .fetch_one(pool)
    };
    worker.run(pool, build).await.unwrap();
    let tested_at = receipt().await.unwrap();
    worker.run(pool, build).await.unwrap();
    assert_eq!(receipt().await.unwrap(), tested_at);
}

#[tokio::test]
async fn worker_rechecks_quorum_at_submission_and_reuses_the_template_reservation() {
    let Some((_test, db)) = fresh_db().await else {
        return;
    };
    let pool = db.pool();
    seed_hosts(pool).await;
    let directory = tempfile::tempdir().unwrap();
    let build = seed_downloaded(pool, directory.path()).await;
    let quorate = Arc::new(AtomicBool::new(true));
    let writes = Arc::new(AtomicUsize::new(0));
    let preparing = Arc::new(AtomicBool::new(true));
    let router = Router::new()
        .route("/api2/json/nodes", get(async || Json(json!({"data": [
            {"node": "example-offline", "status": "offline"},
            {"node": "example-maintenance", "status": "online"},
            {"node": "example-online", "status": "online"}
        ]}))))
        .route("/api2/json/pools/nephos", get(async || Json(json!({"data": {"members": []}}))))
        .route("/api2/json/nodes/example-online/tasks", get({
            let quorate = quorate.clone();
            move |axum::extract::Query(query): axum::extract::Query<std::collections::HashMap<String, String>>| {
                let quorate = quorate.clone();
                let preparing = preparing.clone();
                async move {
                    if query.contains_key("vmid") && preparing.swap(false, Ordering::SeqCst) {
                        quorate.store(false, Ordering::SeqCst);
                    }
                    Json(json!({"data": []}))
                }
            }
        }))
        .route("/api2/json/nodes/example-maintenance/tasks", get(async || Json(json!({"data": []}))))
        .route("/api2/json/nodes/example-online/storage/nas/content", get(async move || {
            Json(json!({"data": [{"volid": format!("nas:import/nephos-{build}.qcow2"), "content": "import", "size": 2048}]}))
        }))
        .route("/api2/json/cluster/status", get({
            let quorate = quorate.clone();
            move || {
                let quorate = quorate.clone();
                async move { Json(json!({"data": [{"type": "cluster", "name": "example", "quorate": u8::from(quorate.load(Ordering::SeqCst))}]})) }
            }
        }))
        .route("/api2/json/nodes/example-online/qemu", axum::routing::post({
            let writes = writes.clone();
            move || {
                let writes = writes.clone();
                async move {
                    writes.fetch_add(1, Ordering::SeqCst);
                    StatusCode::GATEWAY_TIMEOUT
                }
            }
        }));
    let worker = test_worker(mock_pve(router).await, directory.path());
    assert!(matches!(
        worker.run(pool, build).await,
        Err(Error::ReadOnly)
    ));
    assert_eq!(build_label(pool, build).await, "pending");
    let checkpoint = || {
        sqlx::query_as::<_, (i32, Uuid)>(
            "select template_vmid, template_create_token from image_builds where id = $1",
        )
        .bind(build)
        .fetch_one(pool)
    };
    let pin = checkpoint().await.unwrap();
    assert_eq!(writes.load(Ordering::SeqCst), 0);
    quorate.store(true, Ordering::SeqCst);
    assert!(matches!(
        worker.run(pool, build).await,
        Err(Error::Download(DownloadError::Pve(PveError::Api {
            status: 504,
            ..
        })))
    ));
    assert_eq!(build_label(pool, build).await, "pending");
    assert_eq!(checkpoint().await.unwrap(), pin);
    assert_eq!(writes.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn project_rename_completes_while_import_waits_on_proxmox() {
    let Some((_test, db)) = fresh_db().await else {
        return;
    };
    let pool = db.pool();
    let directory = tempfile::tempdir().unwrap();
    let build = seed_downloaded(pool, directory.path()).await;
    let started = Arc::new(Notify::new());
    let resumed = Arc::new(Notify::new());
    let pve = mock_pve(Router::new()
        .route("/api2/json/nodes", get(async || Json(json!({"data": []}))))
        .route("/api2/json/nodes/example-online/tasks", get(async || Json(json!({"data": []}))))
        .route("/api2/json/nodes/example-online/storage/nas/content", get({
            let started = started.clone();
            let resumed = resumed.clone();
            move || {
                let started = started.clone();
                let resumed = resumed.clone();
                async move {
                    started.notify_one();
                    resumed.notified().await;
                    Json(json!({"data": [{"volid": format!("nas:import/nephos-{build}.qcow2"), "content": "import", "size": 2048}]}))
                }
            }
        })))
    .await;
    let worker = test_worker(pve, directory.path());
    let run = worker.run(pool, build);
    tokio::pin!(run);
    tokio::select! {
        result = &mut run => panic!("worker settled before the mock replied: {result:?}"),
        () = started.notified() => {}
    }
    tokio::time::timeout(
        Duration::from_secs(2),
        sqlx::query("update projects set name = 'renamed' where name = 'images'").execute(pool),
    )
    .await
    .unwrap()
    .unwrap();
    resumed.notify_one();
    assert!(matches!(run.await, Err(Error::NoStorage)));
}

async fn seed_downloaded(pool: &PgPool, directory: &std::path::Path) -> Uuid {
    let build = seed_project_build(pool, Some("nas:import/disk.qcow2")).await;
    let bytes = qcow2_fixture();
    let filename = format!("nephos-{build}.qcow2");
    tokio::fs::write(directory.join(&filename), bytes)
        .await
        .unwrap();
    sqlx::query(
        "update image_builds set checksum = $2, nas_volid = $3,
         import_download_node = 'example-online', import_download_storage = 'nas',
         size_bytes = $4 where id = $1",
    )
    .bind(build)
    .bind(format!("sha256:{}", sha256(&bytes)))
    .bind(format!("nas:import/{filename}"))
    .bind(bytes.len() as i64)
    .execute(pool)
    .await
    .unwrap();
    build
}

async fn seed_hosts(pool: &PgPool) {
    sqlx::query(
        "with h as (insert into hosts (id, name, pve_node, cpu_threads, memory_mib, maintenance)
           values ('0190e0a0-0000-7000-8000-000000000001', 'example-offline', 'example-offline', 4, 8192, false),
                  ('0190e0a0-0000-7000-8000-000000000002', 'example-maintenance', 'example-maintenance', 4, 8192, true),
                  ('0190e0a0-0000-7000-8000-000000000003', 'example-online', 'example-online', 4, 8192, false) returning id)
         insert into host_storages (host_id, pve_storage) select id, 'nas' from h",
    )
    .execute(pool)
    .await
    .unwrap();
}

fn test_worker(pve: PveClient, directory: &std::path::Path) -> ImportWorker {
    ImportWorker {
        pve: pve.with_write_quorum(),
        origin: Some(Url::parse("https://example.com").unwrap()),
        storage: "nas".into(),
        directory: Some(directory.to_owned()),
        deadlines: Default::default(),
    }
}

impl ImportWorker {
    pub(crate) async fn with_downloaded_test_image(
        pool: &PgPool,
        directory: &std::path::Path,
        mock: impl AsyncFnOnce(Uuid, usize) -> PveClient,
    ) -> (Self, Uuid) {
        seed_hosts(pool).await;
        let build = seed_downloaded(pool, directory).await;
        let pve = mock(build, qcow2_fixture().len()).await;
        (test_worker(pve, directory), build)
    }
}

async fn build_label(pool: &PgPool, build: Uuid) -> String {
    sqlx::query_scalar("select test_result::text from image_builds where id = $1")
        .bind(build)
        .fetch_one(pool)
        .await
        .unwrap()
}
