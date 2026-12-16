//! Mocked guard and request tests for replacing the boot disk of a VM and
//! freeing the old one (IMG-12).
mod common;
use common::{Fake, UPID};
use pve_client::{Error, PveClient};
use serde_json::{Value, json};

const OLD: &str = "local-lvm:vm-10001-disk-0";
const CONFIG: &str = "/nodes/node-1/qemu/10001/config";
const TEMPLATE_CONFIG: &str = "/nodes/node-1/qemu/19001/config";
const TASKS: &str = "/nodes/node-1/tasks?vmid=10001&source=active";

async fn fixture() -> (Fake, PveClient) {
    let f = Fake::start().await;
    f.pool(&[10001, 19001]);
    f.on(
        "GET",
        "/nodes/node-1/qemu/10001/status/current",
        json!({"status": "stopped", "qmpstatus": "stopped"}),
    );
    f.on(
        "GET",
        TEMPLATE_CONFIG,
        json!({"tags": "nephos-managed", "template": 1, "boot": "order=scsi0",
               "scsi0": "local-lvm:base-19001-disk-0,size=3G"}),
    );
    f.on("GET", TASKS, json!([]));
    f.on("PUT", CONFIG, json!(UPID));
    let c = f.client();
    (f, c)
}

fn config(f: &Fake, extra: Value) {
    let mut c = json!({"tags": "nephos-managed", "digest": "abcd", "boot": "order=scsi0",
                       "scsi0": OLD, "scsi1": "local-lvm:vm-20001-disk-0,size=5G"});
    for (key, value) in extra.as_object().unwrap() {
        c[key] = value.clone();
    }
    f.on("GET", CONFIG, c);
}

#[tokio::test]
async fn replaces_the_boot_disk_by_importing_the_template_disk() {
    let (f, c) = fixture().await;
    config(&f, json!({}));
    assert_eq!(
        c.boot_disk(10001).await.unwrap().unwrap().volid,
        OLD,
        "the boot disk is read from the boot order"
    );
    let upid = c
        .replace_boot_disk(10001, OLD, 19001, "local-lvm")
        .await
        .unwrap();
    assert!(upid.is_some());
    let writes = f.mutations();
    assert_eq!(writes.len(), 1);
    let body = &writes[0].body;
    assert!(
        body.contains("scsi0=local-lvm%3A0%2Cimport-from%3Dlocal-lvm%3Abase-19001-disk-0"),
        "{body}"
    );
    assert!(body.contains("digest=abcd"));
    assert!(!body.contains("scsi1"), "data volumes are never part of it");
}

#[tokio::test]
async fn a_second_call_after_the_swap_sends_nothing() {
    let (f, c) = fixture().await;
    config(
        &f,
        json!({"scsi0": "local-lvm:vm-10001-disk-2,size=3G", "unused0": OLD}),
    );
    let upid = c
        .replace_boot_disk(10001, OLD, 19001, "local-lvm")
        .await
        .unwrap();
    assert!(upid.is_none());
    assert!(f.mutations().is_empty());
}

#[tokio::test]
async fn replace_refuses_without_writing() {
    let (f, c) = fixture().await;
    config(&f, json!({}));
    // not a template
    f.on(
        "GET",
        TEMPLATE_CONFIG,
        json!({"tags": "nephos-managed", "scsi0": "local-lvm:base-19001-disk-0"}),
    );
    assert!(
        c.replace_boot_disk(10001, OLD, 19001, "local-lvm")
            .await
            .is_err()
    );
    // the VM is its own source
    assert!(
        c.replace_boot_disk(10001, OLD, 10001, "local-lvm")
            .await
            .is_err()
    );
    // a bad storage name
    assert!(
        c.replace_boot_disk(10001, OLD, 19001, "bad storage")
            .await
            .is_err()
    );
    // a boot disk another VMID owns
    let foreign = "local-lvm:vm-99999-disk-0";
    config(&f, json!({"scsi0": foreign}));
    assert!(
        c.replace_boot_disk(10001, foreign, 19001, "local-lvm")
            .await
            .is_err()
    );
    assert!(f.mutations().is_empty());
}

#[tokio::test]
async fn replace_waits_for_a_stopped_unlocked_idle_vm() {
    let (f, c) = fixture().await;
    config(&f, json!({}));
    f.on(
        "GET",
        "/nodes/node-1/qemu/10001/status/current",
        json!({"status": "running", "qmpstatus": "running"}),
    );
    let e = c
        .replace_boot_disk(10001, OLD, 19001, "local-lvm")
        .await
        .unwrap_err();
    assert!(matches!(e, Error::NotStopped { vmid: 10001 }), "{e}");
    f.on(
        "GET",
        "/nodes/node-1/qemu/10001/status/current",
        json!({"status": "stopped", "qmpstatus": "stopped", "lock": "snapshot"}),
    );
    let e = c
        .replace_boot_disk(10001, OLD, 19001, "local-lvm")
        .await
        .unwrap_err();
    assert!(matches!(e, Error::Locked { .. }), "{e}");
    f.on(
        "GET",
        "/nodes/node-1/qemu/10001/status/current",
        json!({"status": "stopped", "qmpstatus": "stopped"}),
    );
    f.on("GET", TASKS, json!([{"type": "qmconfig"}]));
    let e = c
        .replace_boot_disk(10001, OLD, 19001, "local-lvm")
        .await
        .unwrap_err();
    assert!(matches!(e, Error::Locked { .. }), "{e}");
    assert!(f.mutations().is_empty());
}

#[tokio::test]
async fn deletes_only_the_unused_entry_of_the_exact_volume() {
    let (f, c) = fixture().await;
    config(
        &f,
        json!({"scsi0": "local-lvm:vm-10001-disk-2,size=3G",
               "unused0": "local-lvm:vm-10001-disk-1",
               "unused1": OLD}),
    );
    let upid = c.delete_unused_volume(10001, OLD).await.unwrap();
    assert!(upid.is_some());
    let writes = f.mutations();
    assert_eq!(writes.len(), 1);
    assert!(
        writes[0].body.contains("delete=unused1"),
        "{}",
        writes[0].body
    );
    assert!(!writes[0].body.contains("unused0"));
    assert!(writes[0].body.contains("digest=abcd"));
}

#[tokio::test]
async fn deleting_a_volume_that_is_gone_is_a_no_op() {
    let (f, c) = fixture().await;
    config(&f, json!({"scsi0": "local-lvm:vm-10001-disk-2,size=3G"}));
    assert!(c.delete_unused_volume(10001, OLD).await.unwrap().is_none());
    assert!(f.mutations().is_empty());
}

#[tokio::test]
async fn delete_refuses_anything_that_is_not_an_unused_disk_of_the_vm() {
    let (f, c) = fixture().await;
    // still the boot disk
    config(&f, json!({}));
    assert!(c.delete_unused_volume(10001, OLD).await.is_err());
    // attached in a second place as well
    config(&f, json!({"unused0": OLD, "scsi2": OLD}));
    assert!(c.delete_unused_volume(10001, OLD).await.is_err());
    // a data volume of another VMID, listed as unused
    let data = "local-lvm:vm-20001-disk-0";
    config(&f, json!({"unused0": data}));
    assert!(c.delete_unused_volume(10001, data).await.is_err());
    // not a volume id
    assert!(c.delete_unused_volume(10001, "../etc").await.is_err());
    // locked
    config(
        &f,
        json!({"unused0": OLD, "scsi0": "local-lvm:vm-10001-disk-2"}),
    );
    f.on(
        "GET",
        "/nodes/node-1/qemu/10001/status/current",
        json!({"status": "stopped", "qmpstatus": "stopped", "lock": "backup"}),
    );
    assert!(matches!(
        c.delete_unused_volume(10001, OLD).await.unwrap_err(),
        Error::Locked { .. }
    ));
    assert!(f.mutations().is_empty());
}

#[tokio::test]
async fn a_vm_outside_the_pool_is_refused_before_anything_is_sent() {
    let (f, c) = fixture().await;
    f.pool(&[19001]);
    config(&f, json!({}));
    assert!(
        c.replace_boot_disk(10001, OLD, 19001, "local-lvm")
            .await
            .is_err()
    );
    assert!(c.delete_unused_volume(10001, OLD).await.is_err());
    assert!(f.mutations().is_empty());
}

#[tokio::test]
async fn regenerates_the_cloudinit_drive_of_a_nephos_vm_only() {
    let (f, c) = fixture().await;
    config(&f, json!({}));
    f.on("PUT", "/nodes/node-1/qemu/10001/cloudinit", json!(null));
    c.regenerate_cloudinit(10001).await.unwrap();
    let writes = f.mutations();
    assert_eq!(writes.len(), 1);
    assert_eq!(writes[0].path, "/nodes/node-1/qemu/10001/cloudinit");
    f.pool(&[19001]);
    assert!(c.regenerate_cloudinit(10001).await.is_err());
    assert_eq!(f.mutations().len(), 1);
}

#[tokio::test]
async fn grows_only_the_boot_disk_to_an_absolute_size() {
    let (f, c) = fixture().await;
    config(&f, json!({}));
    f.on("PUT", "/nodes/node-1/qemu/10001/resize", json!(null));
    assert!(
        c.resize_boot_disk(10001, "scsi0", 20)
            .await
            .unwrap()
            .is_none()
    );
    let writes = f.mutations();
    assert_eq!(writes.len(), 1);
    let body = &writes[0].body;
    assert!(
        body.contains("disk=scsi0") && body.contains("size=20G"),
        "{body}"
    );
    assert!(body.contains("digest=abcd"));
    // a data disk, a bad size, a lock: nothing is sent
    assert!(c.resize_boot_disk(10001, "scsi1", 20).await.is_err());
    assert!(c.resize_boot_disk(10001, "scsi0", 0).await.is_err());
    f.on(
        "GET",
        "/nodes/node-1/qemu/10001/status/current",
        json!({"status": "stopped", "qmpstatus": "stopped", "lock": "backup"}),
    );
    assert!(matches!(
        c.resize_boot_disk(10001, "scsi0", 20).await.unwrap_err(),
        Error::Locked { .. }
    ));
    assert_eq!(f.mutations().len(), 1);
}
