//! Proxmox contract shapes for job ownership, replay and marked archive retention.

mod common;

use common::Fake;
use reqwest::Method;
use serde_json::{Value, json};
use uuid::Uuid;

const VMID: u32 = 10001;
const JOBS: &str = "/cluster/backup";
const CONTENT: &str = "/nodes/node-1/storage/backup-nfs/content";
const DELETE_TASK: &str =
    "UPID:node-1:0003A2F1:00F4B5C2:6750A1B3:imgdel:10001@backup-nfs:nephos@pve!panel:";

async fn world() -> (Fake, Uuid, String) {
    let fake = Fake::start().await;
    let id = Uuid::now_v7();
    fake.vm(
        VMID,
        Some(&format!("nephos-managed;nephos-uid-{id}")),
        false,
    )
    .pool(&[VMID])
    .on("GET", CONTENT, json!([]));
    (fake, id, format!("nephos-vm-{id}"))
}

fn jobs(owned: Option<Value>) -> Value {
    let mut jobs = vec![
        json!({"id":"pool-weekly", "pool":"nephos", "storage":"backup-nfs"}),
        json!({"id":"hand-made", "vmid":"10001", "schedule":"04:00"}),
    ];
    jobs.extend(owned);
    json!(jobs)
}

fn owned_job(marker: &str, schedule: &str) -> Value {
    json!({
        "id": marker, "comment": marker, "vmid": "10001", "storage": "backup-nfs",
        "schedule": schedule, "enabled": 1, "notes-template": marker,
        "prune-backups": {"keep-all": 1}
    })
}

#[tokio::test]
async fn lost_create_reply_reuses_the_same_job_then_change_and_clear_touch_only_that_job() {
    let (fake, id, marker) = world().await;
    let job_path = format!("{JOBS}/{marker}");
    let absent = jobs(None);
    fake.on_seq(
        "GET",
        JOBS,
        vec![
            absent.clone(),
            jobs(Some(owned_job(&marker, "01:00"))),
            jobs(Some(owned_job(&marker, "01:00"))),
            jobs(Some(owned_job(&marker, "mon 03:00"))),
            absent,
        ],
    );
    // Model a committed POST whose successful reply does not reach the caller.
    fake.on_status("POST", JOBS, 503, json!({"message":"reply lost"}))
        .on("PUT", &job_path, Value::Null)
        .on("DELETE", &job_path, Value::Null);
    let client = fake.client();

    assert!(
        client
            .sync_vm_backup_schedule(id, VMID, "01:00", 2)
            .await
            .is_err()
    );
    client
        .sync_vm_backup_schedule(id, VMID, "01:00", 2)
        .await
        .unwrap();
    client
        .sync_vm_backup_schedule(id, VMID, "mon 03:00", 3)
        .await
        .unwrap();
    client.remove_vm_backup_schedule(id, VMID).await.unwrap();
    client.remove_vm_backup_schedule(id, VMID).await.unwrap();

    let mutations = fake.mutations();
    assert_eq!(
        mutations
            .iter()
            .map(|r| (&r.method, r.path.as_str()))
            .collect::<Vec<_>>(),
        vec![
            (&Method::POST, JOBS),
            (&Method::PUT, job_path.as_str()),
            (&Method::DELETE, job_path.as_str())
        ]
    );
    let form = url::form_urlencoded::parse(mutations[0].body.as_bytes())
        .into_owned()
        .collect::<std::collections::BTreeMap<_, _>>();
    assert_eq!(form.len(), 8);
    for (key, value) in [
        ("id", marker.as_str()),
        ("comment", &marker),
        ("notes-template", &marker),
        ("vmid", "10001"),
        ("enabled", "1"),
        ("storage", "backup-nfs"),
        ("schedule", "01:00"),
        ("prune-backups", "keep-all=1"),
    ] {
        assert_eq!(form.get(key).map(String::as_str), Some(value));
    }
    assert!(mutations[1].body.contains("schedule=mon+03%3A00"));
}

#[tokio::test]
async fn exact_id_collision_and_wrong_vm_identity_are_refused() {
    let (fake, id, marker) = world().await;
    let client = fake.client();
    let mut collision = owned_job(&marker, "01:00");
    collision["comment"] = json!("hand-made");
    fake.on("GET", JOBS, jobs(Some(collision)));
    assert!(
        client
            .sync_vm_backup_schedule(id, VMID, "01:00", 2)
            .await
            .is_err()
    );
    assert!(client.remove_vm_backup_schedule(id, VMID).await.is_err());
    fake.on("GET", JOBS, jobs(None));
    fake.vm(VMID, Some("nephos-managed;nephos-uid-renamed"), false);
    assert!(
        client
            .sync_vm_backup_schedule(id, VMID, "01:00", 2)
            .await
            .is_err()
    );
    assert!(fake.mutations().is_empty());
}

#[tokio::test]
async fn pruning_deletes_oldest_marked_archives_and_preserves_manual_backups() {
    let (fake, id, marker) = world().await;
    let archive = |suffix| format!("backup-nfs:backup/vzdump-qemu-10001-{suffix}.vma.zst");
    let manual = archive("2026_01_01-010000");
    let almost = archive("2026_01_01-020000");
    let old = archive("2026_01_02-010000");
    let next = "backup-nfs:backup/vm/10001/2026-01-03T01:00:00Z";
    let newest = archive("2026_01_04-010000");
    let other = "backup-nfs:backup/vzdump-qemu-10002-2026_01_01-010000.vma.zst";
    fake.on("GET", JOBS, jobs(Some(owned_job(&marker, "01:00"))))
        .on(
            "GET",
            CONTENT,
            json!([
                {"volid": newest, "notes": marker, "ctime": 4},
                {"volid": old, "notes": marker, "ctime": 2},
                {"volid": other, "notes": marker, "ctime": 0},
                {"volid": manual, "notes": "manual", "ctime": 0},
                {"volid": almost, "notes": marker, "ctime": 5},
                {"volid": next, "notes": marker, "ctime": 3},
            ]),
        )
        .on(
            "GET",
            &format!("{CONTENT}/{almost}"),
            json!({"notes": format!("{marker}\nmanual")}),
        )
        .on("GET", &format!("{CONTENT}/{old}"), json!({"notes": marker}))
        .on(
            "GET",
            &format!("{CONTENT}/{next}"),
            json!({"notes": marker}),
        )
        .on(
            "GET",
            &format!("{CONTENT}/{newest}"),
            json!({"notes": marker}),
        )
        .on("DELETE", &format!("{CONTENT}/{old}"), json!(DELETE_TASK))
        .on("DELETE", &format!("{CONTENT}/{next}"), json!(DELETE_TASK))
        .on(
            "GET",
            &format!("/nodes/node-1/tasks/{DELETE_TASK}/status"),
            json!({"status": "stopped", "exitstatus": "OK"}),
        );
    fake.client()
        .sync_vm_backup_schedule(id, VMID, "01:00", 1)
        .await
        .unwrap();
    let mutations = fake.mutations();
    assert_eq!(mutations.len(), 2);
    assert!(mutations.iter().all(|r| r.method == Method::DELETE));
    assert!(mutations[0].path.ends_with("2026_01_02-010000.vma.zst"));
    assert!(mutations[1].path.ends_with("2026-01-03T01:00:00Z"));
}
