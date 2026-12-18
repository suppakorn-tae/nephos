//! Exercise save admission, guest cleanup and recovery against a mock Proxmox.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use axum::{
    Json, Router,
    extract::{Path, Request, State},
    http::{Method, StatusCode},
    response::{IntoResponse, Response},
    routing::delete,
};
use serde_json::{Value, json};

use super::*;
use crate::testutil::{fresh_db, mock_pve_recovery, seed_build, seed_release};

const SOURCE: u32 = 10001;
const TASK: &str = "UPID:node-1:1:1:1:task:10001:nephos@pve!test:";
const CLONE_TASK: &str = "UPID:node-1:2:1:1:qmclone:10001:nephos@pve!test:";

#[derive(Clone)]
struct Guest {
    config: Value,
    running: bool,
}

#[derive(Default)]
struct MockState {
    guests: BTreeMap<u32, Guest>,
    calls: Vec<(u32, String, String)>,
    fail_clean: bool,
    fail_delete_once: bool,
    lose_clone_response: Option<StatusCode>,
    reject_test_boot: bool,
    source_config_reads: usize,
    start_source_at_capture_quorum: bool,
    start_source_before_capture: bool,
    start_source_at_clone: bool,
    lose_snapshot_response: bool,
    live_clones: usize,
    snapshots: BTreeMap<String, (Guest, String)>,
    fail_clone_poll_once: bool,
    clone_task_polls: usize,
    fail_clone_with_disk: bool,
    fail_disk_delete_once: bool,
    storage_disks: BTreeMap<String, u32>,
    lock_source_after_clone: bool,
    source_lock: Option<&'static str>,
}

async fn fixture() -> (
    nephos_store::TestDatabase,
    nephos_store::Database,
    SaveRequest,
) {
    let (db, connection) = fresh_db().await.expect("test database");
    let pool = connection.pool();
    let source_image = seed_build(
        pool,
        seed_release(pool, "ubuntu-source").await,
        &Default::default(),
    )
    .await;
    let project: Uuid =
        sqlx::query_scalar("insert into projects(name) values ('images') returning id")
            .fetch_one(pool)
            .await
            .unwrap();
    let release = sqlx::query_scalar(
        "insert into image_releases(project_id, distro, release, display_name, offered)
         values ($1, 'custom', 'saved', 'Saved', true) returning id",
    )
    .bind(project)
    .fetch_one(pool)
    .await
    .unwrap();
    let source = sqlx::query_scalar(
        "with vpc_r as (
            insert into resources(project_id, kind, name) values ($1, 'vpc', 'vpc') returning id
         ), vpc as (
            insert into vpcs(id, vrf_vni, sdn_zone) select id, 1, 'zone1' from vpc_r returning id
         ), subnet_r as (
            insert into resources(project_id, kind, name) values ($1, 'subnet', 'subnet') returning id
         ), subnet as (
            insert into subnets(id, vpc_id, cidr, vni, vnet_id)
              select subnet_r.id, vpc.id, '10.10.40.0/24', 101, 'nxsub1' from subnet_r, vpc returning id
         ), vm_r as (
            insert into resources(project_id, kind, name) values ($1, 'vm', 'source') returning id
         ), storage as (
            insert into storage_classes(name) values ('fast') returning id
         ), vmid as (
            insert into vmids(vmid, purpose) values (10001, 'vm') returning vmid
         )
         insert into virtual_machines(id, vmid, subnet_id, image_build_id, boot_storage_class_id,
               vcpu, memory_mib, boot_disk_gib, mac_address, login_user, power_state, desired_power)
         select vm_r.id, vmid.vmid, subnet.id, $2, storage.id, 1, 512, 8,
                '02:00:00:00:00:01', 'ubuntu', 'stopped', 'stopped'
         from vm_r, vmid, subnet, storage returning id",
    ).bind(project).bind(source_image).fetch_one(pool).await.unwrap();
    (
        db,
        connection,
        SaveRequest {
            project,
            release,
            source,
            build: Uuid::now_v7(),
        },
    )
}

async fn worker(
    req: &SaveRequest,
    owned: bool,
    running: bool,
) -> (ImportWorker, Arc<Mutex<MockState>>) {
    let source = Guest {
        config: json!({
            "name": "source", "tags": if owned { "nephos-managed" } else { "foreign" },
            "description": format!("nephos-uid-{}", req.source),
            "boot": "order=scsi0", "scsi0": "local:vm-10001-disk-0",
            "ide2": "local:vm-10001-cloudinit,media=cdrom",
            "net0": "virtio=02:00:00:00:00:01,bridge=nxsub1", "ciuser": "ubuntu",
            "ipconfig0": "ip=10.10.40.2/24", "sshkeys": "source-key",
        }),
        running,
    };
    let state = Arc::new(Mutex::new(MockState {
        guests: BTreeMap::from([(SOURCE, source)]),
        ..Default::default()
    }));
    let pve = mock_pve_recovery(
        Router::new()
            .route(
                "/api2/json/nodes/node-1/storage/nas/content/{volid}",
                delete(delete_disk),
            )
            .fallback(proxmox)
            .with_state(state.clone()),
    )
    .await;
    (
        ImportWorker {
            pve: pve.with_write_quorum(),
            origin: None,
            storage: "nas".into(),
            directory: None,
            deadlines: Default::default(),
        },
        state,
    )
}

async fn delete_disk(
    State(state): State<Arc<Mutex<MockState>>>,
    Path(volid): Path<String>,
) -> Response {
    let mut state = state.lock().unwrap();
    if state.fail_disk_delete_once {
        state.fail_disk_delete_once = false;
        return StatusCode::BAD_GATEWAY.into_response();
    }
    assert_ne!(state.storage_disks.remove(&volid).unwrap(), SOURCE);
    Json(json!({"data": TASK})).into_response()
}

async fn proxmox(State(state): State<Arc<Mutex<MockState>>>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let body = axum::body::to_bytes(body, 8192).await.unwrap();
    let form = String::from_utf8(body.to_vec()).unwrap();
    let query = parts.uri.query().unwrap_or_default();
    let path: Vec<_> = parts
        .uri
        .path()
        .trim_start_matches("/api2/json/")
        .split('/')
        .collect();
    let mut state = state.lock().unwrap();
    let data = match path.as_slice() {
        ["pools", "nephos"] => {
            let members: Vec<_> = state
                .guests
                .keys()
                .map(|id| json!({"type": "qemu", "vmid": id, "node": "node-1"}))
                .collect();
            json!({"members": members})
        }
        ["cluster", "status"] => {
            if state.start_source_at_capture_quorum && state.source_config_reads == 3 {
                state.guests.get_mut(&SOURCE).unwrap().running = true;
            }
            json!([{"type": "cluster", "name": "cluster", "quorate": 1}])
        }
        ["cluster", "resources"] => json!(
            state
                .guests
                .keys()
                .map(|id| { json!({"type": "qemu", "vmid": id, "node": "node-1"}) })
                .collect::<Vec<_>>()
        ),
        ["cluster", "nextid"] => {
            let id: u32 = query.strip_prefix("vmid=").unwrap().parse().unwrap();
            if state.guests.contains_key(&id) {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({
                        "data": null, "message": "Parameter verification failed.",
                        "errors": {"vmid": format!("VM {id} already exists")}
                    })),
                )
                    .into_response();
            }
            json!(id.to_string())
        }
        ["access", "permissions"] => json!({
            "/storage/nas": {"Datastore.Allocate": 1}, "/vms": {"VM.Audit": 1},
            "/pool": {"Pool.Audit": 1}
        }),
        ["nodes", "node-1", "storage", "nas", "content"] => {
            json!(
                state
                    .storage_disks
                    .iter()
                    .map(|(volid, vmid)| {
                        json!({"volid": volid, "vmid": vmid, "content": "images"})
                    })
                    .collect::<Vec<_>>()
            )
        }
        ["nodes", "node-1", "tasks"] => json!([]),
        ["nodes", "node-1", "tasks", task, "status"] if *task == CLONE_TASK => {
            state.clone_task_polls += 1;
            if state.fail_clone_poll_once {
                state.fail_clone_poll_once = false;
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
            json!({"status": "stopped", "exitstatus": if state.fail_clone_with_disk { "copy failed" } else { "OK" }})
        }
        ["nodes", "node-1", "tasks", _, "status"] => {
            json!({"status": "stopped", "exitstatus": "OK"})
        }
        ["nodes", "node-1", "qemu", id, operation @ ..] => {
            let vmid: u32 = id.parse().unwrap();
            let method = parts.method;
            if method != Method::GET {
                state.calls.push((vmid, operation.join("/"), form.clone()));
            }
            match (method, operation) {
                (Method::GET, ["config"]) => {
                    state.source_config_reads += usize::from(vmid == SOURCE);
                    let mut config = state.guests[&vmid].config.clone();
                    if let Some(lock) = state.source_lock.filter(|_| vmid == SOURCE) {
                        config["lock"] = json!(lock);
                    }
                    config
                }
                (Method::GET, ["status", "current"]) => {
                    json!({"status": if state.guests[&vmid].running { "running" } else { "stopped" }})
                }
                (Method::GET, ["snapshot"]) => json!(
                    state.snapshots.iter().map(|(name, (guest, description))| json!({
                        "name": name, "description": description, "vmstate": u8::from(guest.running)
                    })).collect::<Vec<_>>()
                ),
                (Method::POST, ["snapshot"]) => {
                    assert_eq!(vmid, SOURCE);
                    if std::mem::take(&mut state.start_source_before_capture) {
                        state.guests.get_mut(&SOURCE).unwrap().running = true;
                    }
                    let fields = form_fields(&form);
                    assert_eq!(fields["vmstate"], "1");
                    let captured = state.guests[&SOURCE].clone();
                    assert!(
                        state
                            .snapshots
                            .insert(
                                fields["snapname"].clone(),
                                (captured, fields["description"].clone())
                            )
                            .is_none()
                    );
                    if std::mem::take(&mut state.lose_snapshot_response) {
                        return StatusCode::BAD_GATEWAY.into_response();
                    }
                    json!(TASK)
                }
                (Method::DELETE, ["snapshot", name]) => {
                    assert_eq!(vmid, SOURCE);
                    assert!(state.source_lock.is_none(), "deleted past a lock");
                    assert!(state.snapshots.remove(*name).is_some());
                    json!(TASK)
                }
                (Method::POST, ["clone"]) => {
                    if vmid == SOURCE
                        && (std::mem::take(&mut state.start_source_before_capture)
                            || std::mem::take(&mut state.start_source_at_clone))
                    {
                        state.guests.get_mut(&SOURCE).unwrap().running = true;
                    }
                    let fields = form_fields(&form);
                    let mut guest = if let Some(name) = fields.get("snapname") {
                        let captured = &state.snapshots[name].0;
                        assert!(!captured.running);
                        captured.clone()
                    } else {
                        let guest = state.guests[&vmid].clone();
                        state.live_clones += usize::from(guest.running);
                        guest
                    };
                    guest.running = false;
                    let new_id: u32 = fields["newid"].parse().unwrap();
                    let config = guest.config.as_object_mut().unwrap();
                    config.remove("template");
                    config.insert("name".into(), json!(fields["name"]));
                    if let Some(description) = fields.get("description") {
                        assert_eq!(fields["full"], "1");
                        assert_eq!(fields["pool"], "nephos");
                        assert_eq!(fields["storage"], "nas");
                        config.insert("description".into(), json!(description));
                        if state.fail_clone_with_disk {
                            for name in ["disk-0", "cloudinit"] {
                                state.storage_disks.insert(
                                    format!("nas:{new_id}/vm-{new_id}-{name}.qcow2"),
                                    new_id,
                                );
                            }
                            return Json(json!({"data": CLONE_TASK})).into_response();
                        }
                    }
                    assert!(state.guests.insert(new_id, guest).is_none());
                    if state.lock_source_after_clone {
                        state.source_lock = Some("snapshot-delete");
                    }
                    if let Some(status) = state.lose_clone_response.take() {
                        return (status, Json(json!({"data": null}))).into_response();
                    }
                    json!(if fields.contains_key("description") {
                        CLONE_TASK
                    } else {
                        TASK
                    })
                }
                (Method::PUT, ["config"]) => {
                    let fields =
                        reqwest::Url::parse(&format!("http://example.com/?{form}")).unwrap();
                    let config = state
                        .guests
                        .get_mut(&vmid)
                        .unwrap()
                        .config
                        .as_object_mut()
                        .unwrap();
                    for (key, value) in fields.query_pairs() {
                        if key == "delete" {
                            for key in value.split(',') {
                                assert!(config.remove(key).is_some());
                            }
                        } else {
                            config.insert(key.into_owned(), json!(value));
                        }
                    }
                    Value::Null
                }
                (Method::POST, ["status", "start"]) => {
                    let guest = state.guests.get_mut(&vmid).unwrap();
                    assert!(guest.config.get("net0").is_none());
                    assert!(guest.config.get("sshkeys").is_none());
                    guest.running = true;
                    json!(TASK)
                }
                (Method::POST, ["status", "shutdown" | "stop"]) => {
                    state.guests.get_mut(&vmid).unwrap().running = false;
                    json!(TASK)
                }
                (Method::POST, ["agent", "ping"]) => Value::Null,
                (Method::POST, ["agent", "exec"]) => {
                    let pid = if form.contains("machine-id") { 1 } else { 2 };
                    json!({"pid": pid})
                }
                (Method::GET, ["agent", "exec-status"]) => {
                    let failed = query == "pid=1" && state.fail_clean;
                    json!({"exited": true, "exitcode": i32::from(failed), "out-data": "status: done"})
                }
                (Method::POST, ["termproxy" | "vncproxy"]) if state.reject_test_boot => {
                    return StatusCode::BAD_REQUEST.into_response();
                }
                (Method::POST, ["termproxy"]) => {
                    json!({"ticket": "ticket", "port": "5900", "user": "user"})
                }
                (Method::POST, ["template"]) => {
                    let guest = state.guests.get_mut(&vmid).unwrap();
                    assert!(!guest.running);
                    guest.config["template"] = json!(1);
                    json!(TASK)
                }
                (Method::DELETE, []) => {
                    assert!(query.is_empty() || query == "destroy-unreferenced-disks=1");
                    if state.fail_delete_once {
                        state.fail_delete_once = false;
                        return StatusCode::BAD_REQUEST.into_response();
                    }
                    assert!(state.guests.remove(&vmid).is_some());
                    json!(TASK)
                }
                _ => return StatusCode::NOT_FOUND.into_response(),
            }
        }
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    Json(json!({"data": data})).into_response()
}

fn form_fields(form: &str) -> BTreeMap<String, String> {
    reqwest::Url::parse(&format!("http://example.com/?{form}"))
        .unwrap()
        .query_pairs()
        .into_owned()
        .collect()
}

async fn assert_save(pool: &PgPool, request: &SaveRequest, expected: &str) {
    let (result, allocated, no_volume, test_vmid, source, reason): (
        String,
        Option<i32>,
        bool,
        Option<i32>,
        Uuid,
        String,
    ) = sqlx::query_as(
        "select test_result::text, template_vmid, nas_volid is null, import_test_vmid,
                from_vm_id, reason::text from image_builds where id = $1",
    )
    .bind(request.build)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(result, expected);
    assert_eq!(reason, "saved_vm");
    assert_eq!(source, request.source);
    assert!(no_volume);
    assert!(test_vmid.is_none());
    assert_eq!(allocated.is_some(), expected != "failed");

    let held = sqlx::query_scalar::<_, i32>("select vmid from vmids order by vmid")
        .fetch_all(pool)
        .await
        .unwrap();
    let mut expected: Vec<_> = allocated.into_iter().chain([SOURCE as i32]).collect();
    expected.sort_unstable();
    assert_eq!(held, expected);
}

mod lock;

#[tokio::test]
async fn stopped_owned_vm_produces_one_clean_template_even_after_a_lost_clone_response() {
    for status in [
        StatusCode::OK,
        StatusCode::BAD_GATEWAY,
        StatusCode::SERVICE_UNAVAILABLE,
        StatusCode::GATEWAY_TIMEOUT,
    ] {
        check_lost_clone_response(status).await;
    }
}

async fn check_lost_clone_response(status: StatusCode) {
    let (_test, db, req) = fixture().await;
    let pool = db.pool();
    let (worker, state) = worker(&req, true, false).await;
    state.lock().unwrap().lose_clone_response = Some(status);
    for _ in 0..2 {
        assert_eq!(worker.queue_save(pool, &req).await.unwrap(), req.build);
    }
    let jobs: Vec<String> =
        sqlx::query_scalar("select dedupe_key from jobs where job_type = 'image_import'")
            .fetch_all(pool)
            .await
            .unwrap();
    assert_eq!(jobs, [format!("image_import:{}", req.build)]);
    assert!(worker.run(pool, req.build).await.is_err());
    assert_save(pool, &req, "pending").await;
    worker.run(pool, req.build).await.unwrap();
    worker.run(pool, req.build).await.unwrap();
    assert_save(pool, &req, "full").await;
    let state = state.lock().unwrap();
    assert_eq!(state.guests.len(), 2);
    assert!(state.guests[&SOURCE].config.get("net0").is_some());
    assert!(state.snapshots.is_empty());
    let calls = &state.calls;
    let timeline: Vec<_> = calls
        .iter()
        .map(|(id, step, _)| (*id, step.as_str()))
        .collect();
    assert_eq!(
        timeline
            .iter()
            .filter(|&&(vmid, _)| vmid == SOURCE)
            .collect::<Vec<_>>(),
        [
            &(SOURCE, "snapshot"),
            &(SOURCE, "clone"),
            &(
                SOURCE,
                format!("snapshot/ns{}", req.build.simple()).as_str()
            )
        ]
    );
    let clone = calls
        .iter()
        .find(|(_, step, _)| step == "template")
        .unwrap()
        .0;
    let steps: Vec<_> = calls
        .iter()
        .filter(|(id, _, _)| *id == clone)
        .map(|(_, step, _)| step.as_str())
        .collect();
    assert_eq!(
        steps,
        [
            "config",
            "status/start",
            "agent/ping",
            "agent/exec",
            "agent/exec",
            "agent/exec",
            "status/shutdown",
            "template",
            "clone"
        ]
    );
    assert!(calls.iter().any(|(_, step, form)| step == "agent/exec"
        && form.contains(
            "command=cloud-init&command=clean&command=--logs&command=--machine-id&command=--seed"
        )));
    assert!(
        calls
            .iter()
            .any(|(id, step, _)| *id != clone && step.is_empty())
    );
}

#[tokio::test]
async fn admission_refuses_foreign_and_live_running_vms_without_mutation() {
    let (_test, db, req) = fixture().await;
    for (owned, running) in [(false, false), (true, true)] {
        let (worker, state) = worker(&req, owned, running).await;
        let error = worker.queue_save(db.pool(), &req).await.unwrap_err();
        assert!(matches!(
            (owned, error),
            (false, SaveError::NotFound) | (true, SaveError::NotStopped)
        ));
        assert!(state.lock().unwrap().calls.is_empty());
    }
    assert!(!sqlx::query_scalar::<_, bool>(
        "select exists(select 1 from jobs) or exists(select 1 from image_builds where reason = 'saved_vm')"
    ).fetch_one(db.pool()).await.unwrap());
}

#[tokio::test]
async fn failed_guest_cleanup_retries_deletion_and_releases_the_clone_reservation() {
    let (_test, db, req) = fixture().await;
    let pool = db.pool();
    let (worker, state) = worker(&req, true, false).await;
    {
        let mut state = state.lock().unwrap();
        state.fail_clean = true;
        state.fail_delete_once = true;
    }
    worker.queue_save(pool, &req).await.unwrap();
    assert!(worker.run(pool, req.build).await.is_err());
    worker.run(pool, req.build).await.unwrap();
    worker.run(pool, req.build).await.unwrap();
    assert_save(pool, &req, "failed").await;
    let state = state.lock().unwrap();
    assert_eq!(state.guests.keys().copied().collect::<Vec<_>>(), [SOURCE]);
    assert_eq!(
        state
            .calls
            .iter()
            .filter(|(_, step, _)| step == "clone")
            .count(),
        1
    );
    assert_eq!(
        state
            .calls
            .iter()
            .filter(|(_, step, _)| step.is_empty())
            .count(),
        2
    );
    assert!(!state.calls.iter().any(|(_, step, _)| step == "template"));
}

#[tokio::test]
async fn failed_test_boot_removes_both_the_template_and_the_test_clone() {
    let (_test, db, req) = fixture().await;
    let pool = db.pool();
    let (worker, state) = worker(&req, true, false).await;
    state.lock().unwrap().reject_test_boot = true;
    worker.queue_save(pool, &req).await.unwrap();
    worker.run(pool, req.build).await.unwrap();
    worker.run(pool, req.build).await.unwrap();
    assert_save(pool, &req, "failed").await;
    let state = state.lock().unwrap();
    assert_eq!(state.guests.keys().copied().collect::<Vec<_>>(), [SOURCE]);
    assert_eq!(
        state
            .calls
            .iter()
            .filter(|(_, step, _)| step == "template")
            .count(),
        1
    );
    assert_eq!(
        state
            .calls
            .iter()
            .filter(|(_, step, _)| step.is_empty())
            .count(),
        2
    );
}

#[tokio::test]
async fn worker_rechecks_power_after_admission_before_allocating_or_cloning() {
    let (_test, db, req) = fixture().await;
    let pool = db.pool();
    let (worker, state) = worker(&req, true, false).await;
    worker.queue_save(pool, &req).await.unwrap();
    state
        .lock()
        .unwrap()
        .guests
        .get_mut(&SOURCE)
        .unwrap()
        .running = true;
    worker.run(pool, req.build).await.unwrap();
    assert_save(pool, &req, "failed").await;
    assert!(state.lock().unwrap().calls.is_empty());
}

#[tokio::test]
async fn source_started_before_the_final_status_read_is_refused() {
    let (_test, db, req) = fixture().await;
    let pool = db.pool();
    let (worker, state) = worker(&req, true, false).await;
    worker.queue_save(pool, &req).await.unwrap();
    state.lock().unwrap().start_source_at_capture_quorum = true;

    assert!(matches!(
        worker.run(pool, req.build).await,
        Err(Error::CleanupPending)
    ));
    age_clone_checkpoint(pool, req.build).await;
    worker.run(pool, req.build).await.unwrap();
    assert_save(pool, &req, "failed").await;
    let state = state.lock().unwrap();
    assert!(state.guests[&SOURCE].running);
    assert!(state.calls.is_empty());
}

#[tokio::test]
async fn source_started_after_the_final_status_read_is_never_cloned_live() {
    let (_test, db, req) = fixture().await;
    let pool = db.pool();
    let (worker, state) = worker(&req, true, false).await;
    worker.queue_save(pool, &req).await.unwrap();
    state.lock().unwrap().start_source_before_capture = true;

    let result = worker.run(pool, req.build).await;
    {
        let state = state.lock().unwrap();
        assert!(state.guests[&SOURCE].running);
        assert_eq!(state.live_clones, 0);
        assert!(!state.calls.iter().any(|(_, step, _)| step == "clone"));
    }
    assert!(matches!(result, Err(Error::CleanupPending)));
    age_clone_checkpoint(pool, req.build).await;
    worker.run(pool, req.build).await.unwrap();
    assert_save(pool, &req, "failed").await;
    assert!(state.lock().unwrap().snapshots.is_empty());
}

#[tokio::test]
async fn retry_clones_the_stopped_snapshot_even_if_the_source_has_since_started() {
    let (_test, db, req) = fixture().await;
    let pool = db.pool();
    let (worker, state) = worker(&req, true, false).await;
    worker.queue_save(pool, &req).await.unwrap();
    state.lock().unwrap().lose_snapshot_response = true;
    assert!(worker.run(pool, req.build).await.is_err());
    assert_save(pool, &req, "pending").await;
    age_clone_checkpoint(pool, req.build).await;
    state.lock().unwrap().start_source_at_clone = true;

    worker.run(pool, req.build).await.unwrap();
    assert_save(pool, &req, "full").await;
    let state = state.lock().unwrap();
    assert!(state.guests[&SOURCE].running);
    assert_eq!(state.live_clones, 0);
    assert!(state.snapshots.is_empty());
    assert_eq!(
        state
            .calls
            .iter()
            .filter(|(_, step, _)| step == "snapshot")
            .count(),
        1
    );
}

#[tokio::test]
async fn retry_waits_for_the_checkpointed_clone_upid() {
    let (_test, db, req) = fixture().await;
    let pool = db.pool();
    let (worker, state) = worker(&req, true, false).await;
    state.lock().unwrap().fail_clone_poll_once = true;
    worker.queue_save(pool, &req).await.unwrap();

    assert!(worker.run(pool, req.build).await.is_err());
    let upid: String = sqlx::query_scalar("select save_clone_upid from image_builds where id = $1")
        .bind(req.build)
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(upid, CLONE_TASK);
    assert_save(pool, &req, "pending").await;
    worker.run(pool, req.build).await.unwrap();
    assert_save(pool, &req, "full").await;
    let state = state.lock().unwrap();
    assert_eq!(state.clone_task_polls, 2);
    assert_eq!(
        state
            .calls
            .iter()
            .filter(|(id, step, _)| *id == SOURCE && step == "clone")
            .count(),
        1
    );
}

#[tokio::test]
async fn failed_clone_keeps_vmid_reserved_until_orphan_disks_are_removed() {
    let (_test, db, req) = fixture().await;
    let pool = db.pool();
    let (worker, state) = worker(&req, true, false).await;
    {
        let mut state = state.lock().unwrap();
        state.fail_clone_with_disk = true;
        state.fail_disk_delete_once = true;
        state
            .storage_disks
            .insert("nas:10001/vm-10001-disk-0.qcow2".into(), SOURCE);
    }
    worker.queue_save(pool, &req).await.unwrap();
    assert!(matches!(
        worker.run(pool, req.build).await,
        Err(Error::CleanupPending)
    ));
    age_clone_checkpoint(pool, req.build).await;
    assert!(worker.run(pool, req.build).await.is_err());
    let held: bool = sqlx::query_scalar(
        "select exists(select 1 from vmids v join image_builds b on v.vmid = b.template_vmid
                       where b.id = $1 and b.test_result = 'failed')",
    )
    .bind(req.build)
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(held);
    assert_eq!(state.lock().unwrap().storage_disks.len(), 3);

    worker.run(pool, req.build).await.unwrap();
    worker.run(pool, req.build).await.unwrap();
    assert_save(pool, &req, "failed").await;
    assert_eq!(
        state
            .lock()
            .unwrap()
            .storage_disks
            .values()
            .copied()
            .collect::<Vec<_>>(),
        [SOURCE]
    );
}

pub(super) async fn age_clone_checkpoint(pool: &PgPool, build: Uuid) {
    sqlx::query("update image_builds set template_create_token = uuidv7(interval '-3 minutes') where id = $1")
        .bind(build).execute(pool).await.unwrap();
}
