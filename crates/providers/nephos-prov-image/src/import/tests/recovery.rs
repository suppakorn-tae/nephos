//! Retrying an interrupted project test clone with a separate recovery token.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use axum::extract::Path;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{delete, get};
use axum::{Json, Router};
use pve_client::Config;
use serde_json::json;

use super::*;

const MARKER: &str = "nephos-create-token=0190e0a0-0000-7000-8000-000000000001";
const UPID: &str = "UPID:node-1:00000001:00000001:00000001:qmdestroy:10002:recovery@pve!cleanup:";
const DISK_UPID: &str =
    "UPID:node-1:00000002:00000002:00000002:imgdel:10002@nas:recovery@pve!cleanup:";
const VOLID: &str = "nas:10002/vm-10002-disk-0.qcow2";
const AUTH: &str = "PVEAPIToken=recovery@pve!cleanup=recovery-secret";

/// What this fake Proxmox still holds for the reserved VMID. A destroy removes
/// the guest and the disks its config references; an orphan disk survives it.
#[derive(Default)]
struct Held {
    guest: AtomicBool,
    disk: AtomicBool,
    orphan: bool,
    destroys: AtomicU32,
    disk_deletes: AtomicU32,
}

struct Case {
    configured: bool,
    locked: bool,
    guest: bool,
    disk: bool,
    orphan: bool,
    released: bool,
    destroys: u32,
    disk_deletes: u32,
}

fn proxmox(held: &Arc<Held>, locked: bool, name: String) -> Router {
    let (free, inventory, destroy, content, drop_disk) = (
        held.clone(),
        held.clone(),
        held.clone(),
        held.clone(),
        held.clone(),
    );
    let status = || async { Json(json!({"data":{"status":"stopped","exitstatus":"OK"}})) };
    Router::new()
        .route(
            "/api2/json/pools/nephos",
            get(async || Json(json!({"data":{"members":[{"type":"qemu","vmid":10001,"node":"node-1"}]}}))),
        )
        .route(
            "/api2/json/nodes/node-1/qemu/10001/config",
            get(async || Json(json!({"data":{"tags":pve_client::DEFAULT_TAG,"description":MARKER}}))),
        )
        .route("/api2/json/nodes/node-1/tasks", get(async || Json(json!({"data":[]}))))
        .route(
            "/api2/json/cluster/status",
            get(async || Json(json!({"data":[{"type":"cluster","quorate":1}]}))),
        )
        .route(
            "/api2/json/access/permissions",
            get(async || Json(json!({"data":{"/pool":{"Pool.Audit":1},"/vms":{"VM.Audit":1}}}))),
        )
        .route(
            "/api2/json/cluster/nextid",
            get(async move || {
                if free.guest.load(Ordering::SeqCst) {
                    let error = json!({"data":null,"message":"Parameter verification failed.",
                        "errors":{"vmid":"VM 10002 already exists"}});
                    (StatusCode::BAD_REQUEST, Json(error))
                } else {
                    (StatusCode::OK, Json(json!({"data":"10002"})))
                }
            }),
        )
        .route(
            "/api2/json/cluster/resources",
            get(async move || {
                let guests = if inventory.guest.load(Ordering::SeqCst) {
                    json!([{"type":"qemu","vmid":10002,"node":"node-1"}])
                } else {
                    json!([])
                };
                Json(json!({"data":guests}))
            }),
        )
        .route(
            "/api2/json/nodes/node-1/qemu/10002/config",
            get(async move || {
                let mut config = json!({"name":name,"description":MARKER,"tags":pve_client::DEFAULT_TAG,
                    "scsi0":VOLID});
                if locked {
                    config["lock"] = json!("clone");
                }
                Json(json!({"data":config}))
            }),
        )
        .route(
            "/api2/json/nodes/node-1/qemu/10002",
            delete(async move |headers: HeaderMap| {
                assert_eq!(headers["authorization"], AUTH);
                assert_eq!(destroy.destroys.fetch_add(1, Ordering::SeqCst), 0, "duplicate destroy");
                destroy.guest.store(false, Ordering::SeqCst);
                if !destroy.orphan {
                    destroy.disk.store(false, Ordering::SeqCst);
                }
                Json(json!({"data":UPID}))
            }),
        )
        .route(
            "/api2/json/nodes/node-1/storage/nas/content",
            get(async move || {
                let volumes = if content.disk.load(Ordering::SeqCst) {
                    json!([{"volid":VOLID,"vmid":10002,"content":"images"}])
                } else {
                    json!([])
                };
                Json(json!({"data":volumes}))
            }),
        )
        .route(
            "/api2/json/nodes/node-1/storage/nas/content/{volid}",
            delete(async move |Path(volid): Path<String>, headers: HeaderMap| {
                assert_eq!(volid, VOLID);
                assert_eq!(headers["authorization"], AUTH);
                assert_eq!(drop_disk.disk_deletes.fetch_add(1, Ordering::SeqCst), 0, "duplicate delete");
                drop_disk.disk.store(false, Ordering::SeqCst);
                Json(json!({"data":DISK_UPID}))
            }),
        )
        .route(&format!("/api2/json/nodes/node-1/tasks/{UPID}/status"), get(status))
        .route(&format!("/api2/json/nodes/node-1/tasks/{DISK_UPID}/status"), get(status))
}

#[tokio::test]
async fn an_interrupted_clone_releases_its_vmid_only_after_the_guest_and_disks_are_gone() {
    #[rustfmt::skip]
    let cases = [
        // The stranded guest is reclaimed and PVE removes the disks it references.
        Case { configured: true, locked: false, guest: true, disk: true, orphan: false, released: true, destroys: 1, disk_deletes: 0 },
        // Without the recovery token nothing is touched and the reservation stays.
        Case { configured: false, locked: false, guest: true, disk: true, orphan: false, released: false, destroys: 0, disk_deletes: 0 },
        // A stale clone lock needs root@pam: the operator condition keeps the reservation.
        Case { configured: true, locked: true, guest: true, disk: true, orphan: false, released: false, destroys: 0, disk_deletes: 0 },
        // A disk that survives the destroy is reaped before the VMID is released.
        Case { configured: true, locked: false, guest: true, disk: true, orphan: true, released: true, destroys: 1, disk_deletes: 1 },
        // A retry that finds the guest already absent still verifies and reaps the disk.
        Case { configured: true, locked: false, guest: false, disk: true, orphan: true, released: true, destroys: 0, disk_deletes: 1 },
        // An orphan disk that cannot be reaped keeps the reservation.
        Case { configured: false, locked: false, guest: false, disk: true, orphan: true, released: false, destroys: 0, disk_deletes: 0 },
        // Guest and disks both absent: nothing left to hold the VMID.
        Case { configured: false, locked: false, guest: false, disk: false, orphan: false, released: true, destroys: 0, disk_deletes: 0 },
    ];
    for case in cases {
        let Some((_test, db)) = fresh_db().await else {
            return;
        };
        let pool = db.pool();
        let id = seed_project_build(pool, Some("nas:import/image.qcow2")).await;
        sqlx::query("insert into vmids (vmid, purpose) values (10001, 'template'), (10002, 'vm')")
            .execute(pool)
            .await
            .unwrap();
        sqlx::query(
            "update image_builds set template_vmid = 10001, import_test_vmid = 10002,
                import_test_started_at = now() - interval '3 minutes', checksum = $2 where id = $1",
        )
        .bind(id)
        .bind(format!("sha256:{}", "ab".repeat(32)))
        .execute(pool)
        .await
        .unwrap();

        let held = Arc::new(Held {
            guest: case.guest.into(),
            disk: case.disk.into(),
            orphan: case.orphan,
            ..Held::default()
        });
        let app = proxmox(&held, case.locked, crate::testboot::test_vm_name(id, 10002));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let config =
            Config::new(&format!("http://{addr}"), "nephos@pve!panel", "test-token").unwrap();
        let config = if case.configured {
            config
                .with_recovery_token("recovery@pve!cleanup", "recovery-secret")
                .unwrap()
        } else {
            config
        };
        let worker = ImportWorker::configured(PveClient::new(config).unwrap()).unwrap();
        worker.run(pool, id).await.unwrap();
        worker.run(pool, id).await.unwrap();

        let (label, checkpoint, reserved): (String, Option<i32>, bool) = sqlx::query_as(
            "select test_result::text, import_test_vmid,
                exists(select 1 from vmids where vmid = 10002)
             from image_builds where id = $1",
        )
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(label, "failed");
        assert_eq!(checkpoint, (!case.released).then_some(10002));
        assert_eq!(reserved, !case.released);
        assert_eq!(held.destroys.load(Ordering::SeqCst), case.destroys);
        assert_eq!(held.disk_deletes.load(Ordering::SeqCst), case.disk_deletes);
        // The reservation is released only when neither the guest nor a disk is left.
        let left = held.guest.load(Ordering::SeqCst) || held.disk.load(Ordering::SeqCst);
        assert_eq!(left, !case.released, "guest or disk left behind");
        server.abort();
    }
}
