//! Exercises catalog copies through the image worker and guarded Proxmox client.

use std::sync::{Arc, Mutex};

use axum::extract::{Form, FromRequest, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use serde_json::{Value, json};
use sqlx::{PgPool, Row};

use super::*;
use crate::import::{ImportWorker, mark_failed};
use crate::testutil::{fresh_db, mock_pve};

const SOURCE: u32 = 11500;
const FOREIGN: u32 = 11501;
const STORAGE: &str = "backup-nfs";

#[tokio::test]
async fn catalog_clone_survives_source_changes_and_deletion() {
    let Some((_test, db)) = fresh_db().await else {
        return;
    };
    let pool = db.pool();
    let (source, project, copy) = seed(pool, "manual").await;
    let (worker, pve) = fake_worker(Mode::LostResponse).await;

    // The clone completes, but the worker loses the submission response.
    assert!(worker.run(pool, copy.build_id).await.is_err());
    let pending: Option<i32> = sqlx::query_scalar(
        "select template_vmid from image_builds where id = $1 and test_result = 'pending'",
    )
    .bind(copy.build_id)
    .fetch_one(pool)
    .await
    .unwrap();
    let target = pending.unwrap();
    assert_ne!(target as u32, SOURCE);
    assert!(
        !mark_failed(&mut pool.acquire().await.unwrap(), copy.build_id)
            .await
            .unwrap()
    );
    worker.run(pool, copy.build_id).await.unwrap();

    // Edit and then remove the original build and its Proxmox template.
    sqlx::query("update image_builds set test_result = 'failed', packages = null where id = $1")
        .bind(source)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("delete from projects where id = $1")
        .bind(project)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("delete from vmids where vmid = $1")
        .bind(SOURCE as i32)
        .execute(pool)
        .await
        .unwrap();
    {
        let mut fake = pve.lock().unwrap();
        fake.source_exists = false;
    }
    worker.run(pool, copy.build_id).await.unwrap();
    let mut tx = pool.begin().await.unwrap();
    let retry = admit(&mut tx, project, source, "shared-image")
        .await
        .unwrap();
    assert_eq!(retry.build_id, copy.build_id);
    assert_eq!(retry.test_result, "full");
    assert!(!retry.created);
    tx.commit().await.unwrap();

    let catalog = sqlx::query(
        "select r.project_id, r.source_id, r.offered, b.template_vmid, b.nas_volid, b.packages,
                exists(select 1 from vmids where vmid = b.template_vmid and purpose = 'template') as reserved
         from image_builds b join image_releases r on r.id = b.release_id where b.id = $1",
    )
    .bind(copy.build_id)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(catalog.get::<Option<Uuid>, _>("project_id"), None);
    assert_eq!(catalog.get::<Option<Uuid>, _>("source_id"), None);
    assert!(catalog.get::<bool, _>("offered"));
    assert_eq!(catalog.get::<i32, _>("template_vmid"), target);
    assert_eq!(catalog.get::<Option<String>, _>("nas_volid"), None);
    assert_eq!(catalog.get::<Value, _>("packages"), json!({"agent": "1"}));
    assert!(catalog.get::<bool, _>("reserved"));
    let fake = pve.lock().unwrap();
    assert_eq!(fake.clone_requests, 1);
    assert_eq!(fake.template_requests, 1);
    assert_eq!(
        fake.target_volume(),
        format!("{STORAGE}:{target}/vm-{target}-disk-0.qcow2")
    );
    assert!(fake.target_exists);
    assert_ne!(fake.target_volume(), Fake::source_volume());
}

#[tokio::test]
async fn pre_post_quorum_refusal_retries_with_the_same_vmid() {
    let Some((_test, db)) = fresh_db().await else {
        return;
    };
    let pool = db.pool();
    let (_, _, copy) = seed(pool, "manual").await;
    let (worker, pve) = fake_worker(Mode::QuorumRefusal).await;
    let result = worker.run(pool, copy.build_id).await;
    assert!(
        matches!(result, Err(crate::import::Error::ReadOnly)),
        "{result:?}"
    );
    let (target, cleared): (i32, bool) = sqlx::query_as(
        "select template_vmid, not (catalog_copy ? 'attempt') from image_builds where id = $1",
    )
    .bind(copy.build_id)
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(cleared);
    assert_eq!(pve.lock().unwrap().clone_requests, 0);

    worker.run(pool, copy.build_id).await.unwrap();
    worker.run(pool, copy.build_id).await.unwrap();
    let (result, vmid, offered, reservations) = copy_state(pool, copy.build_id).await;
    assert_eq!(
        (result.as_str(), vmid, offered, reservations),
        ("full", Some(target), true, 2)
    );
    let fake = pve.lock().unwrap();
    assert_eq!(fake.target, target as u32);
    assert_eq!(fake.clone_requests, 1);
    assert_eq!(fake.template_requests, 1);
}

#[tokio::test]
async fn failed_clone_cleans_orphan_disk_and_releases_its_reservation() {
    let Some((_test, db)) = fresh_db().await else {
        return;
    };
    let pool = db.pool();
    let (_, _, copy) = seed(pool, "upload").await;
    let (worker, pve) = fake_worker(Mode::Failed).await;
    worker.run(pool, copy.build_id).await.unwrap();
    worker.run(pool, copy.build_id).await.unwrap();

    assert_eq!(
        copy_state(pool, copy.build_id).await,
        ("failed".to_owned(), None, false, 1)
    );
    let fake = pve.lock().unwrap();
    assert_eq!(fake.clone_requests, 1);
    assert_eq!(fake.removed_disks, 1);
    assert!(!fake.target_exists);
    assert!(!fake.target_disk);
    assert!(fake.source_exists);
}

#[tokio::test]
async fn unconfirmed_template_conversion_is_cleaned_up_without_publication() {
    let Some((_test, db)) = fresh_db().await else {
        return;
    };
    let pool = db.pool();
    let (_, _, copy) = seed(pool, "saved_vm").await;
    let (worker, pve) = fake_worker(Mode::LostTemplateResponse).await;
    assert!(worker.run(pool, copy.build_id).await.is_err());
    // A template flag can be visible even if the conversion later failed.
    // Move the submission checkpoint outside its recovery window.
    sqlx::query(
        "update image_builds set catalog_copy['attempt']['template_started_at'] = $2
         where id = $1",
    )
    .bind(copy.build_id)
    .bind(sqlx::types::Json(time::OffsetDateTime::UNIX_EPOCH))
    .execute(pool)
    .await
    .unwrap();
    worker.run(pool, copy.build_id).await.unwrap();
    worker.run(pool, copy.build_id).await.unwrap();

    assert_eq!(
        copy_state(pool, copy.build_id).await,
        ("failed".to_owned(), None, false, 1)
    );
    let fake = pve.lock().unwrap();
    assert_eq!(fake.clone_requests, 1);
    assert_eq!(fake.template_requests, 1);
    assert!(!fake.target_exists);
    assert!(!fake.target_disk);
}

#[tokio::test]
async fn missing_clone_task_waits_for_inactivity_and_releases_the_vmid() {
    missing_task_cleans_up(Mode::MissingCloneTask, 0).await;
}

#[tokio::test]
async fn crashed_clone_reclaims_only_its_reserved_guest_and_disk() {
    let Some((_test, db)) = fresh_db().await else {
        return;
    };
    let pool = db.pool();
    let (_, _, copy) = seed(pool, "manual").await;
    let (worker, pve) = fake_worker(Mode::CrashedClone).await;

    assert!(matches!(
        worker.run(pool, copy.build_id).await,
        Err(crate::import::Error::CopyPending)
    ));
    let target = pve.lock().unwrap().target;
    assert_eq!(
        copy_state(pool, copy.build_id).await,
        ("pending".to_owned(), Some(target as i32), false, 2)
    );
    {
        let mut fake = pve.lock().unwrap();
        assert!(fake.target_exists && fake.target_disk);
        assert!(fake.deleted_guests.is_empty());
        fake.mutation_active = false;
    }

    worker.run(pool, copy.build_id).await.unwrap();
    worker.run(pool, copy.build_id).await.unwrap();
    assert_eq!(
        copy_state(pool, copy.build_id).await,
        ("failed".to_owned(), None, false, 1)
    );
    let fake = pve.lock().unwrap();
    assert_eq!(fake.clone_requests, 1);
    assert_eq!(fake.template_requests, 0);
    assert_eq!(fake.deleted_guests, [target]);
    assert_eq!(fake.removed_disks, 1);
    assert!(!fake.target_exists && !fake.target_disk);
    assert!(fake.source_exists);
}

#[tokio::test]
async fn crashed_clone_keeps_its_reservation_when_cleanup_is_refused() {
    let Some((_test, db)) = fresh_db().await else {
        return;
    };
    let pool = db.pool();
    let (_, _, copy) = seed(pool, "manual").await;
    let (worker, pve) = fake_worker(Mode::CrashedClone).await;
    assert!(worker.run(pool, copy.build_id).await.is_err());
    let target = {
        let mut fake = pve.lock().unwrap();
        fake.mutation_active = false;
        fake.foreign_references_target = true;
        fake.target
    };
    let guarded = |result| {
        assert!(matches!(
            result,
            Err(crate::import::Error::Download(crate::download::Error::Pve(
                pve_client::Error::Guard(_)
            )))
        ));
    };

    guarded(worker.run(pool, copy.build_id).await);
    {
        let mut fake = pve.lock().unwrap();
        fake.foreign_references_target = false;
        // Report foreign ownership only after the reference scan begins.
        fake.move_target_to_other_pool = true;
    }
    guarded(worker.run(pool, copy.build_id).await);
    {
        let mut fake = pve.lock().unwrap();
        fake.target_pool = None;
        fake.move_target_to_other_pool = false;
        fake.deny_guest_delete = true;
    }
    assert!(matches!(
        worker.run(pool, copy.build_id).await,
        Err(crate::import::Error::Download(crate::download::Error::Pve(
            pve_client::Error::Api { status: 403, .. }
        )))
    ));
    assert_eq!(
        copy_state(pool, copy.build_id).await,
        ("pending".to_owned(), Some(target as i32), false, 2)
    );

    sqlx::query("update image_builds set template_vmid = null where id = $1")
        .bind(copy.build_id)
        .execute(pool)
        .await
        .unwrap();
    pve.lock().unwrap().deny_guest_delete = false;
    guarded(worker.run(pool, copy.build_id).await);
    let fake = pve.lock().unwrap();
    assert!(fake.deleted_guests.is_empty());
    assert_eq!(fake.removed_disks, 0);
    assert!(fake.target_exists && fake.target_disk);
}

#[tokio::test]
async fn missing_conversion_task_waits_for_inactivity_and_releases_the_vmid() {
    missing_task_cleans_up(Mode::MissingConversionTask, 1).await;
}

async fn missing_task_cleans_up(mode: Mode, conversions: u32) {
    let Some((_test, db)) = fresh_db().await else {
        return;
    };
    let pool = db.pool();
    let (_, _, copy) = seed(pool, "manual").await;
    let (worker, pve) = fake_worker(mode).await;
    for _ in 0..2 {
        assert!(matches!(
            worker.run(pool, copy.build_id).await,
            Err(crate::import::Error::CopyPending)
        ));
        let (result, target, offered, reservations) = copy_state(pool, copy.build_id).await;
        assert_eq!(
            (result.as_str(), offered, reservations),
            ("pending", false, 2)
        );
        let fake = pve.lock().unwrap();
        assert_eq!(target, Some(fake.target as i32));
        assert!(fake.target_exists);
    }
    pve.lock().unwrap().mutation_active = false;

    worker.run(pool, copy.build_id).await.unwrap();
    worker.run(pool, copy.build_id).await.unwrap();
    assert_eq!(
        copy_state(pool, copy.build_id).await,
        ("failed".to_owned(), None, false, 1)
    );
    let fake = pve.lock().unwrap();
    assert_eq!(fake.clone_requests, 1);
    assert_eq!(fake.template_requests, conversions);
    assert!(!fake.target_exists);
    assert!(!fake.target_disk);
    assert!(fake.source_exists);
}

#[tokio::test]
async fn destroy_warning_reaps_the_base_disk_before_releasing_the_vmid() {
    let Some((_test, db)) = fresh_db().await else {
        return;
    };
    let pool = db.pool();
    let (_, _, copy) = seed(pool, "manual").await;
    let (worker, pve) = fake_worker(Mode::DestroyWarning).await;
    assert!(worker.run(pool, copy.build_id).await.is_err());
    let (result, target, offered, reservations) = copy_state(pool, copy.build_id).await;
    assert_eq!(
        (result.as_str(), offered, reservations),
        ("pending", false, 2)
    );
    {
        let fake = pve.lock().unwrap();
        assert_eq!(target, Some(fake.target as i32));
        assert!(!fake.target_exists);
        assert!(fake.target_disk);
        assert!(fake.target_volume().contains("/base-"));
        assert_eq!(fake.removed_disks, 0);
    }

    worker.run(pool, copy.build_id).await.unwrap();
    worker.run(pool, copy.build_id).await.unwrap();
    assert_eq!(
        copy_state(pool, copy.build_id).await,
        ("failed".to_owned(), None, false, 1)
    );
    let fake = pve.lock().unwrap();
    assert_eq!(fake.removed_disks, 1);
    assert!(!fake.target_disk);
    assert!(fake.source_exists);
}

async fn copy_state(pool: &PgPool, build: Uuid) -> (String, Option<i32>, bool, i64) {
    sqlx::query_as(
        "select b.test_result::text, b.template_vmid, r.offered, (select count(*) from vmids)
         from image_builds b join image_releases r on r.id = b.release_id where b.id = $1",
    )
    .bind(build)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn seed(pool: &PgPool, reason: &str) -> (Uuid, Uuid, AdmittedCopy) {
    sqlx::query("insert into vmids (vmid, purpose) values ($1, 'template')")
        .bind(SOURCE as i32)
        .execute(pool)
        .await
        .unwrap();
    let (source, project): (Uuid, Uuid) = sqlx::query_as(
        "with p as (insert into projects (name) values ('private-images') returning id),
              r as (insert into image_releases (project_id, distro, release, display_name, login_user)
                    select id, 'custom', 'original', 'Original', 'ubuntu' from p returning id),
              b as (insert into image_builds
                        (release_id, serial, reason, test_result, template_vmid, nas_volid, packages)
                    select id, '1', $2::build_reason, 'full', $1, 'backup-nfs:import/original.qcow2',
                           '{\"agent\": \"1\"}'::jsonb from r returning id)
         select b.id, p.id from b, p",
    )
    .bind(SOURCE as i32).bind(reason).fetch_one(pool).await.unwrap();
    let mut tx = pool.begin().await.unwrap();
    let copy = admit(&mut tx, project, source, "shared-image")
        .await
        .unwrap();
    tx.commit().await.unwrap();
    (source, project, copy)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Normal,
    LostResponse,
    LostTemplateResponse,
    Failed,
    QuorumRefusal,
    MissingCloneTask,
    CrashedClone,
    MissingConversionTask,
    DestroyWarning,
}

struct Fake {
    mode: Mode,
    source_exists: bool,
    clone_requests: u32,
    template_requests: u32,
    removed_disks: u32,
    deleted_guests: Vec<u32>,
    target_exists: bool,
    target_disk: bool,
    target_pool: Option<&'static str>,
    foreign_references_target: bool,
    move_target_to_other_pool: bool,
    deny_guest_delete: bool,
    clone_target_checked: bool,
    mutation_active: bool,
    disk_delete_paused: bool,
    target: u32,
    name: String,
    description: String,
    clone_task: String,
}

impl Fake {
    fn source_volume() -> String {
        format!("{STORAGE}:{SOURCE}/base-{SOURCE}-disk-0.qcow2")
    }

    fn target_volume(&self) -> String {
        let target = self.target;
        let disk = if self.mode == Mode::DestroyWarning && self.template_requests > 0 {
            "base"
        } else {
            "vm"
        };
        format!("{STORAGE}:{target}/{disk}-{target}-disk-0.qcow2")
    }
}

async fn fake_worker(mode: Mode) -> (ImportWorker, Arc<Mutex<Fake>>) {
    let fake = Arc::new(Mutex::new(Fake {
        mode,
        source_exists: true,
        clone_requests: 0,
        template_requests: 0,
        removed_disks: 0,
        deleted_guests: Vec::new(),
        target_exists: false,
        target_disk: false,
        target_pool: (mode != Mode::CrashedClone).then_some("nephos"),
        foreign_references_target: false,
        move_target_to_other_pool: false,
        deny_guest_delete: false,
        clone_target_checked: false,
        mutation_active: true,
        disk_delete_paused: false,
        target: 0,
        name: String::new(),
        description: String::new(),
        clone_task: String::new(),
    }));
    let pve = mock_pve(Router::new().fallback(respond).with_state(fake.clone())).await;
    let worker = ImportWorker {
        pve: pve.with_write_quorum(),
        origin: None,
        storage: STORAGE.to_owned(),
        directory: None,
    };
    (worker, fake)
}

async fn respond(State(state): State<Arc<Mutex<Fake>>>, request: Request) -> Response {
    let method = request.method().clone();
    let uri = request.uri().clone();
    let params = if method == "PUT" || uri.path().ends_with("/clone") {
        Form::<std::collections::HashMap<String, String>>::from_request(request, &())
            .await
            .unwrap()
            .0
    } else {
        std::collections::HashMap::new()
    };
    let mut fake = state.lock().unwrap();
    let path = uri.path().strip_prefix("/api2/json").unwrap();
    let method = method.as_str();
    let base = "/nodes/node-1";
    let target = fake.target;
    let data = match (method, path) {
        ("GET", "/cluster/status")
            if fake.mode == Mode::QuorumRefusal && fake.clone_target_checked =>
        {
            fake.mode = Mode::Normal;
            json!([{"type": "cluster", "quorate": 0}])
        }
        ("GET", "/cluster/status") => json!([]),
        ("GET", "/cluster/resources") => {
            let mut guests = Vec::new();
            if fake.source_exists {
                guests.push(
                    json!({"vmid": SOURCE, "type": "qemu", "node": "node-1", "pool": "nephos"}),
                );
            }
            if fake.mode == Mode::CrashedClone {
                guests.push(
                    json!({"vmid": FOREIGN, "type": "qemu", "node": "node-1", "name": fake.name}),
                );
            }
            if fake.target_exists {
                guests.push(json!({"vmid": target, "type": "qemu", "node": "node-1", "pool": fake.target_pool}));
            }
            json!(guests)
        }
        ("GET", "/cluster/nextid") => {
            fake.clone_target_checked = true;
            let vmid = uri.query().unwrap().strip_prefix("vmid=").unwrap();
            if fake.target_exists && vmid.parse::<u32>().unwrap() == target {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({
                        "data": null,
                        "message": "Parameter verification failed.",
                        "errors": {"vmid": format!("VM {target} already exists")}
                    })),
                )
                    .into_response();
            }
            json!(vmid)
        }
        ("GET", "/access/permissions") => json!({"/vms": {"VM.Audit": 1}}),
        ("GET", "/pools/nephos") => {
            let in_pool = fake.target_exists && fake.target_pool == Some("nephos");
            let members: Vec<_> = [(SOURCE, fake.source_exists), (target, in_pool)]
                .into_iter()
                .filter(|(_, exists)| *exists)
                .map(|(vmid, _)| json!({"vmid": vmid, "type": "qemu", "node": "node-1"}))
                .collect();
            json!({"members": members})
        }
        ("GET", "/nodes/node-1/tasks") => {
            let query = uri.query().unwrap();
            match fake.mode {
                _ if query.contains("source=all") => json!([{"upid": fake.clone_task}]),
                Mode::MissingCloneTask | Mode::CrashedClone
                    if fake.mutation_active
                        && fake.clone_requests > 0
                        && query.contains(&format!("vmid={SOURCE}&")) =>
                {
                    json!([{"type": "qmclone"}])
                }
                Mode::MissingConversionTask
                    if fake.mutation_active
                        && fake.template_requests > 0
                        && query.contains(&format!("vmid={target}&")) =>
                {
                    json!([{"type": "qmtemplate"}])
                }
                _ => json!([]),
            }
        }
        ("GET", _) if path == format!("{base}/tasks/{}/log", fake.clone_task) => {
            json!([{"t": format!("creating a clone of VM {SOURCE} with ID {target}")}])
        }
        ("GET", _) if path.starts_with(&format!("{base}/tasks/")) && path.ends_with("/status") => {
            let kind = path.split(':').nth(5).unwrap();
            let exit = match (kind, fake.mode) {
                ("qmclone", Mode::Failed) => "disk copy failed",
                ("qmtemplate", Mode::DestroyWarning) => "conversion failed",
                ("qmdestroy", Mode::DestroyWarning) => "WARNINGS: 1",
                ("qmclone", Mode::MissingCloneTask | Mode::CrashedClone)
                | ("qmtemplate", Mode::MissingConversionTask) => {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(json!({"errors": {"upid": "no such task"}, "data": null})),
                    )
                        .into_response();
                }
                _ => "OK",
            };
            json!({"status": "stopped", "exitstatus": exit})
        }
        ("GET", _) if path == format!("{base}/qemu/{SOURCE}/config") && fake.source_exists => {
            json!({"template": 1, "tags": pve_client::DEFAULT_TAG, "scsi0": Fake::source_volume()})
        }
        ("GET", _) if path == format!("{base}/qemu/{FOREIGN}/config") => {
            if fake.move_target_to_other_pool {
                fake.target_pool = Some("other");
            }
            let disk = if fake.foreign_references_target {
                fake.target_volume()
            } else {
                format!("{STORAGE}:{FOREIGN}/vm-{FOREIGN}-disk-0.qcow2")
            };
            json!({"name": fake.name, "scsi0": disk})
        }
        ("GET", _) if path == format!("{base}/qemu/{target}/config") && fake.target_exists => {
            if fake.mode == Mode::CrashedClone {
                return Json(json!({"data": {"lock": "clone"}})).into_response();
            }
            json!({"name": fake.name, "description": fake.description, "tags": pve_client::DEFAULT_TAG,
                   "scsi0": fake.target_volume(), "template": fake.template_requests > 0})
        }
        ("GET", _) if path == format!("{base}/storage/{STORAGE}/content") => {
            if fake.target_disk {
                json!([{"vmid": target, "volid": fake.target_volume(), "content": "images", "size": 20}])
            } else {
                json!([])
            }
        }
        ("DELETE", _)
            if path.ends_with(&fake.target_volume().replace('/', "%2F")) && fake.target_disk =>
        {
            if fake.mode == Mode::DestroyWarning && !fake.disk_delete_paused {
                fake.disk_delete_paused = true;
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
            fake.target_disk = false;
            fake.removed_disks += 1;
            json!(upid("imgdel", target))
        }
        ("POST", _) if path == format!("{base}/qemu/{SOURCE}/clone") => {
            assert_eq!(params["full"], "1");
            assert_eq!(params["storage"], STORAGE);
            fake.target = params["newid"].parse().unwrap();
            assert_ne!(fake.target, SOURCE);
            fake.name.clone_from(&params["name"]);
            fake.clone_task = upid("qmclone", SOURCE);
            fake.clone_requests += 1;
            fake.target_disk = true;
            fake.target_exists = fake.mode != Mode::Failed;
            if fake.mode == Mode::LostResponse {
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
            json!(fake.clone_task)
        }
        ("PUT", _) if path == format!("{base}/qemu/{target}/config") && fake.target_exists => {
            fake.description.clone_from(&params["description"]);
            Value::Null
        }
        ("DELETE", _) if path == format!("{base}/qemu/{target}") && fake.target_exists => {
            if fake.deny_guest_delete {
                return StatusCode::FORBIDDEN.into_response();
            }
            if fake.mode == Mode::CrashedClone {
                assert_eq!(uri.query(), Some("skiplock=1"));
            }
            fake.deleted_guests.push(target);
            fake.target_exists = false;
            fake.target_disk = matches!(fake.mode, Mode::DestroyWarning | Mode::CrashedClone);
            json!(upid("qmdestroy", target))
        }
        ("POST", _) if path == format!("{base}/qemu/{target}/template") && fake.target_exists => {
            fake.template_requests += 1;
            if fake.mode == Mode::LostTemplateResponse {
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
            json!(upid("qmtemplate", target))
        }
        _ => panic!("unexpected {method} {path}"),
    };
    Json(json!({"data": data})).into_response()
}

fn upid(kind: &str, vmid: u32) -> String {
    let start = time::OffsetDateTime::now_utc().unix_timestamp();
    format!("UPID:node-1:00000001:00000001:{start:X}:{kind}:{vmid}:nephos@pve!test:")
}
