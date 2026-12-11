//! Mocked guard and request tests for independent volume hotplug and resize.
mod common;
use common::{Fake, UPID};
use pve_client::VolumeOwner;
use serde_json::json;

const VOL: &str = "local-lvm:vm-10001-disk-0";
const CONFIG: &str = "/nodes/node-1/qemu/10002/config";

fn owner() -> VolumeOwner {
    VolumeOwner::from_verified_reservation(10001, "volume", "node-1", "local-lvm").unwrap()
}
async fn fixture() -> Fake {
    let f = Fake::start().await;
    f.pool(&[10002]);
    f.on(
        "GET",
        "/cluster/resources",
        json!([{"type":"qemu","node":"node-1","vmid":10002}]),
    );
    f.on(
        "GET",
        "/cluster/status",
        json!([{"type":"cluster","quorate":1}]),
    );
    f.on("GET", "/cluster/nextid", json!(10001));
    f.on("GET", "/access/permissions", json!({"/vms":{"VM.Audit":1}}));
    f.on(
        "GET",
        "/nodes/node-1/storage/local-lvm/status",
        json!({"type":"lvmthin","shared":0}),
    );
    f.on(
        "GET",
        "/nodes/node-1/storage/local-lvm/content",
        json!([{"volid":VOL,"vmid":10001,"content":"images","size":10737418240u64}]),
    );
    f.on("PUT", CONFIG, json!(null));
    f.on("PUT", "/nodes/node-1/qemu/10002/resize", json!(UPID));
    f
}
fn config(f: &Fake, disk: Option<&str>) {
    let mut c = json!({"tags":"nephos-managed", "digest":"abcd"});
    if let Some(disk) = disk {
        c["scsi1"] = json!(disk);
    }
    f.on("GET", CONFIG, c);
}
#[tokio::test]
async fn attach_detach_retry_and_absolute_resize() {
    let f = fixture().await;
    let c = f.client();
    config(&f, None);
    assert!(
        c.attach_volume_disk(&owner(), 10002, 1, "vol-123")
            .await
            .unwrap()
    );
    assert!(f.mutations()[0].body.contains("digest=abcd"));
    config(&f, Some(&format!("{VOL},serial=vol-123,size=10G")));
    assert!(
        !c.attach_volume_disk(&owner(), 10002, 1, "vol-123")
            .await
            .unwrap()
    );
    c.resize_volume_disk(&owner(), 10002, 1, 12).await.unwrap();
    let resize = &f.mutations()[1].body;
    assert!(
        resize.contains("disk=scsi1")
            && resize.contains("size=12G")
            && resize.contains("digest=abcd")
    );
    assert!(c.detach_volume_disk(&owner(), 10002, 1).await.unwrap());
    assert!(f.mutations()[2].body.contains("delete=scsi1"));
    config(&f, None);
    assert!(!c.detach_volume_disk(&owner(), 10002, 1).await.unwrap());
    assert_eq!(f.mutations().len(), 3);
    assert!(f.mutations().iter().all(|r| !r.path.contains("storage")));
}
#[tokio::test]
async fn refusals_never_write() {
    let f = fixture().await;
    let c = f.client();
    config(&f, Some("local-lvm:vm-99999-disk-0"));
    assert!(
        c.attach_volume_disk(&owner(), 10002, 1, "vol-123")
            .await
            .is_err()
    );
    assert!(c.detach_volume_disk(&owner(), 10002, 1).await.is_err());
    assert!(c.resize_volume_disk(&owner(), 10002, 1, 12).await.is_err());
    config(&f, Some(&format!("{VOL},serial=vol-123")));
    assert!(c.resize_volume_disk(&owner(), 10002, 1, 10).await.is_err());
    assert!(c.resize_volume_disk(&owner(), 10002, 1, 9).await.is_err());
    assert!(
        c.attach_volume_disk(&owner(), 10002, 0, "vol-123")
            .await
            .is_err()
    );
    assert!(c.detach_volume_disk(&owner(), 10002, 31).await.is_err());
    assert!(
        c.attach_volume_disk(&owner(), 10002, 1, "wrong")
            .await
            .is_err()
    );
    f.pool(&[]);
    assert!(c.detach_volume_disk(&owner(), 10002, 1).await.is_err());
    assert!(f.mutations().is_empty());
}

#[tokio::test]
async fn ownership_references_and_pending_changes_refuse_writes() {
    let f = fixture().await;
    let c = f.client();
    config(&f, None);
    f.on(
        "GET",
        "/cluster/resources",
        json!([{"type":"qemu","node":"node-1","vmid":10001}]),
    );
    assert!(
        c.attach_volume_disk(&owner(), 10002, 1, "vol-123")
            .await
            .is_err()
    );
    f.on("GET", "/cluster/resources", json!([{"type":"qemu","node":"node-1","vmid":10002},{"type":"lxc","node":"node-1","vmid":101}]));
    f.on(
        "GET",
        "/nodes/node-1/lxc/101/config",
        json!({"mp0":format!("{VOL},mp=/data")}),
    );
    assert!(
        c.attach_volume_disk(&owner(), 10002, 1, "vol-123")
            .await
            .is_err()
    );
    f.on(
        "GET",
        "/cluster/resources",
        json!([{"type":"qemu","node":"node-1","vmid":10002}]),
    );
    f.on(
        "GET",
        &format!("{CONFIG}?current=1"),
        json!({"tags":"nephos-managed","digest":"abcd","scsi1":VOL}),
    );
    assert!(
        c.attach_volume_disk(&owner(), 10002, 1, "vol-123")
            .await
            .is_err()
    );
    assert!(f.mutations().is_empty());
}

#[tokio::test]
async fn detach_clears_single_unused_reference_and_vm_delete_leaves_it() {
    let f = fixture().await;
    let c = f.client();
    f.on(
        "GET",
        CONFIG,
        json!({"tags":"nephos-managed","digest":"abcd","unused0":VOL}),
    );
    c.detach_volume_disk_for_vm_delete(&owner(), 10002, 1)
        .await
        .unwrap();
    assert!(f.mutations().is_empty());
    assert!(c.detach_volume_disk(&owner(), 10002, 1).await.unwrap());
    assert!(f.mutations()[0].body.contains("delete=unused0"));
    c.attach_volume_disk(&owner(), 10002, 1, "vol-123")
        .await
        .unwrap_err();
    f.on(
        "GET",
        CONFIG,
        json!({"tags":"nephos-managed","digest":"abcd","scsi1":VOL,"unused0":VOL}),
    );
    c.detach_volume_disk_for_vm_delete(&owner(), 10002, 1)
        .await
        .unwrap_err();
    config(&f, Some(VOL));
    f.on(
        "GET",
        "/cluster/resources",
        json!([{"type":"qemu","node":"node-1","vmid":10002},{"type":"qemu","node":"node-1","vmid":10003}]),
    );
    f.on(
        "GET",
        "/nodes/node-1/qemu/10003/config",
        json!({"unused0":VOL}),
    );
    c.detach_volume_disk_for_vm_delete(&owner(), 10002, 1)
        .await
        .unwrap_err();
    assert_eq!(f.mutations().len(), 1);
}
