//! Mocked independent block disk allocation and deletion guards.
mod common;
use common::{Fake, UPID};
use pve_client::{Error, VolumeOwner};
use serde_json::json;

const RESOURCES: &str = "/cluster/resources";
const PERMISSIONS: &str = "/access/permissions";
const STATUS: &str = "/nodes/node-1/storage/local-lvm/status";
const CONTENT: &str = "/nodes/node-1/storage/local-lvm/content";
const VOLID: &str = "local-lvm:vm-10001-disk-0";

fn owner() -> VolumeOwner {
    VolumeOwner::from_verified_reservation(10001, "volume", "node-1", "local-lvm").unwrap()
}

async fn storage() -> Fake {
    let f = Fake::start().await;
    f.on("GET", RESOURCES, json!([]));
    f.on(
        "GET",
        "/cluster/status",
        json!([{"type":"cluster","quorate":1}]),
    );
    f.on("GET", "/cluster/nextid", json!(10001));
    f.on("GET", PERMISSIONS, json!({"/vms":{"VM.Audit":1}}));
    f.on("GET", STATUS, json!({"type":"lvmthin","shared":0}));
    f
}

fn existing(f: &Fake) {
    f.on(
        "GET",
        CONTENT,
        json!([{"volid":VOLID,"vmid":10001,"content":"images"}]),
    );
}

#[tokio::test]
async fn create_and_free_are_retry_safe() {
    let f = storage().await;
    f.on("GET", CONTENT, json!([]));
    f.on("POST", CONTENT, json!(VOLID));
    let c = f.client();
    assert_eq!(c.create_volume_disk(&owner(), 10).await.unwrap(), VOLID);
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
    assert_eq!(c.create_volume_disk(&owner(), 10).await.unwrap(), VOLID);
    f.on("DELETE", &format!("{CONTENT}/{VOLID}"), json!(UPID));
    assert!(c.free_volume_disk(&owner()).await.unwrap().is_some());
    f.on("GET", CONTENT, json!([]));
    assert!(c.free_volume_disk(&owner()).await.unwrap().is_none());
    assert_eq!(f.mutations().len(), 2);
}

#[tokio::test]
async fn active_volume_tasks_are_checked_with_owner_and_errors_propagate() {
    let f = storage().await;
    let path = "/nodes/node-1/tasks";
    f.on("GET", path, json!([]));
    assert!(!f.client().volume_has_active_tasks(&owner()).await.unwrap());
    let req = f.requests().last().unwrap().clone();
    assert!(req.query.contains("vmid=10001"));
    assert!(req.query.contains("source=active"));
    f.on("GET", path, json!([{"upid": UPID}]));
    assert!(f.client().volume_has_active_tasks(&owner()).await.unwrap());
    f.on_status("GET", path, 500, json!({"message":"unavailable"}));
    assert!(f.client().volume_has_active_tasks(&owner()).await.is_err());
}

#[tokio::test]
async fn never_deletes_a_different_name_or_storage() {
    let f = storage().await;
    f.on(
        "GET",
        CONTENT,
        json!([
            {"volid":"other:vm-10001-disk-0","vmid":10001},
            {"volid":"local-lvm:vm-10002-disk-0","vmid":10002},
            {"volid":"local-lvm:vm-10001-disk-1","vmid":10001}
        ]),
    );
    assert!(
        f.client()
            .free_volume_disk(&owner())
            .await
            .unwrap()
            .is_none()
    );
    assert!(f.mutations().is_empty());
    assert!(VolumeOwner::from_verified_reservation(10001, "vm", "node-1", "local-lvm").is_err());
}

#[tokio::test]
async fn foreign_guest_owning_the_vmid_blocks_adoption_and_deletion() {
    let f = storage().await;
    existing(&f);
    let c = f.client();
    for kind in ["qemu", "lxc"] {
        f.on(
            "GET",
            RESOURCES,
            json!([{"type":kind,"node":"node-2","vmid":10001}]),
        );
        assert!(matches!(
            c.create_volume_disk(&owner(), 10).await,
            Err(Error::Guard(_))
        ));
        assert!(matches!(
            c.free_volume_disk(&owner()).await,
            Err(Error::Guard(_))
        ));
    }
    assert!(f.requests().iter().all(|req| req.path == RESOURCES));
    assert!(f.mutations().is_empty());
}

#[tokio::test]
async fn stopped_foreign_guest_with_a_disk_reference_blocks_deletion() {
    let f = storage().await;
    existing(&f);
    for (kind, config) in [
        ("qemu", json!({"scsi1":format!("file={VOLID},size=10G")})),
        ("qemu", json!({"unused0":VOLID})),
        ("lxc", json!({"mp0":format!("volume={VOLID},mp=/data")})),
    ] {
        f.on(
            "GET",
            RESOURCES,
            json!([{"type":kind,"node":"node-1","vmid":101,"status":"stopped","pool":"foreign"}]),
        );
        let path = format!("/nodes/node-1/{kind}/101/config");
        f.on_seq(
            "GET",
            &path,
            vec![json!({"scsi0": "local-lvm:vm-101-disk-0"}), config],
        );
        assert!(matches!(
            f.client().free_volume_disk(&owner()).await,
            Err(Error::Guard(_))
        ));
        let requests = f.requests();
        assert_eq!(requests[requests.len() - 2].path, path);
        assert_eq!(requests[requests.len() - 2].query, "current=1");
        assert_eq!(requests.last().unwrap().query, "current=0");
        assert!(f.mutations().is_empty(), "no DELETE may be sent");
    }
}

#[tokio::test]
async fn malformed_disk_entries_block_deletion() {
    let f = storage().await;
    existing(&f);
    f.on(
        "GET",
        RESOURCES,
        json!([{"type":"qemu","node":"node-1","vmid":101}]),
    );
    let path = "/nodes/node-1/qemu/101/config";
    for config in [
        json!({"unused0": {"file": VOLID}}),
        json!({"scsi0": "file=,size=10G"}),
        json!({"scsi0": "size=10G"}),
        json!({"scsi0": "local-lvm:vm-101-disk-0,invalid"}),
    ] {
        f.on("GET", path, config);
        assert!(matches!(
            f.client().free_volume_disk(&owner()).await,
            Err(Error::Guard(_))
        ));
        assert_eq!(f.requests().last().unwrap().path, path);
        assert!(f.mutations().is_empty(), "no DELETE may be sent");
    }
}

#[tokio::test]
async fn incomplete_audit_access_blocks_deletion() {
    let f = storage().await;
    existing(&f);
    for permissions in [json!({"/vms": {}}), json!({"/vms": {"VM.Audit": 0}})] {
        f.on("GET", PERMISSIONS, permissions);
        assert!(matches!(
            f.client().free_volume_disk(&owner()).await,
            Err(Error::Guard(_))
        ));
        let request = f.requests().pop().unwrap();
        assert_eq!(request.path, PERMISSIONS);
        assert_eq!(request.query, "path=%2Fvms");
        assert!(f.mutations().is_empty(), "no DELETE may be sent");
    }
    f.on("GET", PERMISSIONS, json!({"/vms":{"VM.Audit":1}}));
    f.on(
        "GET",
        RESOURCES,
        json!([{"type":"lxc","node":"node-1","vmid":101}]),
    );
    f.on_status(
        "GET",
        "/nodes/node-1/lxc/101/config",
        403,
        json!({"data":null}),
    );
    assert!(matches!(
        f.client().free_volume_disk(&owner()).await,
        Err(Error::Api { status: 403, .. })
    ));
    assert!(f.mutations().is_empty());
}

#[tokio::test]
async fn permissions_request_failure_blocks_deletion() {
    let f = storage().await;
    existing(&f);
    f.on_status("GET", PERMISSIONS, 500, json!({"data": null}));

    assert!(matches!(
        f.client().free_volume_disk(&owner()).await,
        Err(Error::Api { status: 500, .. })
    ));
    let request = f.requests().pop().unwrap();
    assert_eq!(request.path, PERMISSIONS);
    assert_eq!(request.query, "path=%2Fvms");
    assert!(f.mutations().is_empty(), "no DELETE may be sent");
}

#[tokio::test]
async fn refuses_unverified_owner_and_shared_storage_without_mutation() {
    let f = storage().await;
    f.on("GET", STATUS, json!({"type":"zfspool", "shared":0}));
    for volume in [
        json!({"volid":VOLID,"vmid":10002}),
        json!({"volid":VOLID}),
        json!({"volid":VOLID,"vmid":10001,"content":"backup"}),
    ] {
        f.on("GET", CONTENT, json!([volume]));
        assert!(f.client().free_volume_disk(&owner()).await.is_err());
        assert!(f.mutations().is_empty());
        assert!(f.client().create_volume_disk(&owner(), 10).await.is_err());
        assert!(f.mutations().is_empty());
    }
    f.on("GET", STATUS, json!({"type":"zfspool", "shared":1}));
    assert!(f.client().free_volume_disk(&owner()).await.is_err());
    assert!(f.client().create_volume_disk(&owner(), 10).await.is_err());
    assert!(f.mutations().is_empty());
}

#[tokio::test]
async fn snapshot_clone_cleanup_cannot_free_a_disk_referenced_on_another_node() {
    let f = storage().await;
    existing(&f);
    f.on("GET", "/nodes/node-1/tasks", json!([]));
    f.on(
        "GET",
        RESOURCES,
        json!([{"type":"qemu","node":"node-2","vmid":101}]),
    );
    let base = "local-lvm:base-10001-disk-0";
    for (volid, reference) in [
        (VOLID, VOLID),
        (base, base),
        (base, "local-lvm:base-10001-disk-0/vm-101-disk-0"),
    ] {
        f.on(
            "GET",
            CONTENT,
            json!([{"vmid":10001,"volid":volid,"content":"images"}]),
        );
        f.on(
            "GET",
            "/nodes/node-2/qemu/101/config",
            json!({"scsi0":reference}),
        );
        let error = f
            .recovery_client()
            .free_snapshot_clone_disk("node-1", "local-lvm", 10001)
            .await
            .unwrap_err();
        assert!(
            matches!(error, Error::Guard(ref guard) if guard.to_string().contains("references the disk"))
        );
    }
    assert!(f.mutations().is_empty());
}

#[tokio::test]
async fn orphaned_snapshot_disk_is_reaped_with_the_recovery_token() {
    let f = storage().await;
    existing(&f);
    f.on("GET", "/nodes/node-1/tasks", json!([]));
    f.on("DELETE", &format!("{CONTENT}/{VOLID}"), json!(UPID));
    assert!(matches!(
        f.client()
            .free_snapshot_clone_disk("node-1", "local-lvm", 10001)
            .await,
        Err(Error::RecoveryUnavailable { vmid: 10001, .. })
    ));
    let client = f.recovery_client();
    assert!(
        client
            .free_snapshot_clone_disk("node-1", "local-lvm", 10001)
            .await
            .unwrap()
            .is_some()
    );
    f.on("GET", CONTENT, json!([]));
    assert!(
        client
            .free_snapshot_clone_disk("node-1", "local-lvm", 10001)
            .await
            .unwrap()
            .is_none()
    );
    let writes = f.mutations();
    assert_eq!(writes.len(), 1);
    assert_eq!(
        writes[0].auth,
        "PVEAPIToken=recovery@pve!cleanup=recovery-secret"
    );
}

#[tokio::test]
async fn a_lost_delete_reply_waits_for_the_exact_disk_task() {
    const TASKS: &str = "/nodes/node-1/tasks?source=active&typefilter=imgdel&limit=100";
    let task = |storage: &str, user: &str| {
        format!("UPID:node-1:0003A2F3:00F4B5C2:6750A1B3:imgdel:10001@{storage}:{user}:")
    };
    let f = storage().await;
    existing(&f);
    f.on("GET", "/nodes/node-1/tasks", json!([]));
    f.on("GET", TASKS, json!([]));
    f.on_status("DELETE", &format!("{CONTENT}/{VOLID}"), 500, json!({}));
    let client = f.recovery_client();
    assert!(
        client
            .free_snapshot_clone_disk("node-1", "local-lvm", 10001)
            .await
            .is_err()
    );
    assert_eq!(f.mutations().len(), 1);

    // The task runs under `<vmid>@<storage>`, so the bare VMID filter never lists it.
    let running = task("local-lvm", "recovery@pve!cleanup");
    f.on("GET", TASKS, json!([{"upid": running}]));
    let found = client
        .free_snapshot_clone_disk("node-1", "local-lvm", 10001)
        .await
        .unwrap();
    assert_eq!(found.unwrap().as_str(), running);
    assert_eq!(f.mutations().len(), 1, "a second delete must not start");

    // A task for another storage or credential is not ours to adopt or repeat.
    for other in [
        task("other", "recovery@pve!cleanup"),
        task("local-lvm", "nephos@pve!panel"),
    ] {
        f.on("GET", TASKS, json!([{"upid": other}]));
        let result = client
            .free_snapshot_clone_disk("node-1", "local-lvm", 10001)
            .await;
        assert_eq!(
            matches!(result, Err(Error::Locked { .. })),
            other.contains("nephos@pve"),
            "{other}"
        );
    }
}
