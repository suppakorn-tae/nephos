//! Guard tests: every mutating call is refused, and nothing mutating reaches
//! Proxmox, for an ID below 10000, a VM without the tag and a VM outside the pool.

mod common;

use common::Fake;
use pve_client::{CloneRequest, Error, GuardViolation, PveClient, VmConfigUpdate};

const TAG: Option<&str> = Some("nephos-managed");

/// 10001 and 10004 are Nephos VMs. 10002 is in the pool without the tag, 10003
/// is tagged but outside the pool, 100 is tagged and in the pool but its ID is
/// out of range.
async fn world() -> Fake {
    let f = Fake::start().await;
    f.vm(10001, TAG, true)
        .vm(10004, TAG, false)
        .vm(10002, Some("web"), true)
        .vm(10003, TAG, true)
        .vm(100, TAG, true)
        .pool(&[10001, 10004, 10002, 100]);
    f
}

fn violation(e: Error) -> GuardViolation {
    match e {
        Error::Guard(v) => v,
        other => panic!("expected a guard refusal, got {other:?}"),
    }
}

/// Every mutating or VM-reading call on `vmid`, by name.
async fn all_calls(c: &PveClient, vmid: u32) -> Vec<(&'static str, Result<(), Error>)> {
    let clone = CloneRequest {
        source_vmid: vmid,
        new_vmid: 10050,
        name: Some("copy".into()),
        target_node: None,
        storage: None,
    };
    vec![
        ("status", c.vm_status(vmid).await.map(drop)),
        ("start", c.start_vm(vmid).await.map(drop)),
        ("stop", c.stop_vm(vmid).await.map(drop)),
        ("shutdown", c.shutdown_vm(vmid, 30).await.map(drop)),
        ("delete", c.delete_vm(vmid).await.map(drop)),
        (
            "set_config",
            c.set_vm_config(vmid, &VmConfigUpdate::new().set("cores", 4))
                .await,
        ),
        ("add_tag", c.add_vm_tag(vmid, "extra").await.map(drop)),
        ("clone_from", c.clone_vm(&clone).await.map(drop)),
    ]
}

#[tokio::test]
async fn vmid_below_10000_is_refused_without_sending_anything() {
    let f = world().await;
    let c = f.client();
    for vmid in [0, 1, 100, 9_999] {
        for (name, result) in all_calls(&c, vmid).await {
            let v = violation(result.expect_err(name));
            assert!(
                matches!(v, GuardViolation::VmidOutOfRange { min: 10_000, .. }),
                "{name}: {v:?}"
            );
        }
    }
    // not even a read: the range check needs none
    assert!(f.requests().is_empty(), "{:?}", f.requests());
}

#[tokio::test]
async fn clone_into_an_id_below_10000_is_refused() {
    let f = world().await;
    let req = CloneRequest {
        source_vmid: 10001,
        new_vmid: 9_999,
        name: None,
        target_node: None,
        storage: None,
    };
    let v = violation(f.client().clone_vm(&req).await.unwrap_err());
    assert!(matches!(
        v,
        GuardViolation::VmidOutOfRange { vmid: 9_999, .. }
    ));
    assert!(f.requests().is_empty());
}

#[tokio::test]
async fn vm_without_the_tag_is_refused() {
    let f = world().await;
    for (name, result) in all_calls(&f.client(), 10002).await {
        let v = violation(result.expect_err(name));
        assert!(
            matches!(v, GuardViolation::MissingTag { vmid: 10002, .. }),
            "{name}: {v:?}"
        );
    }
    assert!(f.mutations().is_empty(), "{:?}", f.mutations());
}

#[tokio::test]
async fn vm_outside_the_pool_is_refused() {
    let f = world().await;
    for (name, result) in all_calls(&f.client(), 10003).await {
        // a retried delete of something that is not in the pool is a no-op
        if name == "delete" {
            assert!(result.is_ok());
            continue;
        }
        let v = violation(result.expect_err(name));
        assert!(
            matches!(v, GuardViolation::NotInPool { vmid: 10003, .. }),
            "{name}: {v:?}"
        );
    }
    assert!(f.mutations().is_empty(), "{:?}", f.mutations());
}

#[tokio::test]
async fn clone_new_id_is_checked_and_the_pool_is_forced() {
    let f = world().await;
    f.on(
        "POST",
        "/nodes/node-1/qemu/10001/clone",
        serde_json::json!(common::UPID),
    );
    // the new VMID does not exist yet
    f.on_status(
        "GET",
        "/pools/nephos",
        200,
        serde_json::json!({"data": {"members": [
            {"type": "qemu", "vmid": 10001, "node": "node-1"}
        ]}}),
    );
    let req = CloneRequest {
        source_vmid: 10001,
        new_vmid: 10050,
        name: Some("copy".into()),
        target_node: None,
        storage: None,
    };
    assert!(f.client().clone_vm(&req).await.unwrap().is_some());
    let posts = f.mutations();
    assert_eq!(posts.len(), 1);
    assert!(posts[0].body.contains("pool=nephos"), "{}", posts[0].body);
    assert!(posts[0].body.contains("newid=10050"), "{}", posts[0].body);
}

#[tokio::test]
async fn config_change_cannot_remove_the_tag() {
    let f = world().await;
    let c = f.client();
    for update in [
        VmConfigUpdate::new().set("tags", "web"),
        VmConfigUpdate::new().set("tags", ""),
        VmConfigUpdate::new().delete("tags"),
    ] {
        let v = violation(c.set_vm_config(10001, &update).await.unwrap_err());
        assert!(
            matches!(v, GuardViolation::TagRemoval { vmid: 10001, .. }),
            "{v:?}"
        );
    }
    assert!(f.mutations().is_empty());
}

#[tokio::test]
async fn config_keys_cannot_smuggle_control_parameters() {
    let f = world().await;
    let c = f.client();
    let updates = [
        VmConfigUpdate::new().set("cores=1&delete", 1),
        // Proxmox's own "delete these keys" parameter would drop the tag
        VmConfigUpdate::new().set("delete", "tags"),
        VmConfigUpdate::new().set("delete", "tags,cores"),
        VmConfigUpdate::new().set("Delete", "tags"),
        VmConfigUpdate::new().set("revert", "tags"),
        VmConfigUpdate::new().set("digest", "x"),
        VmConfigUpdate::new().set("skiplock", 1),
        VmConfigUpdate::new().set("force", 1),
        VmConfigUpdate::new().set("background_delay", 1),
        VmConfigUpdate::new().set("node", "node-2"),
        VmConfigUpdate::new().set("vmid", 100),
        VmConfigUpdate::new().set("pool", "other"),
        VmConfigUpdate::new().set("a/b", 1),
        VmConfigUpdate::new().set("", 1),
        VmConfigUpdate::new().delete("tags,cores"),
        VmConfigUpdate::new().delete("delete"),
        VmConfigUpdate::new().delete("cores&delete=tags"),
    ];
    for update in &updates {
        let r = c.set_vm_config(10001, update).await;
        assert!(
            matches!(r, Err(Error::Config(_) | Error::Guard(_))),
            "{update:?}: {r:?}"
        );
    }
    assert!(f.mutations().is_empty(), "{:?}", f.mutations());
}

#[tokio::test]
async fn listing_returns_only_nephos_vms() {
    let f = Fake::start().await;
    f.on(
        "GET",
        "/cluster/resources",
        serde_json::json!([
            {"type": "qemu", "vmid": 10001, "node": "node-1", "pool": "nephos", "tags": "nephos-managed;web", "status": "running"},
            {"type": "qemu", "vmid": 10002, "node": "node-1", "pool": "nephos", "tags": "web"},
            {"type": "qemu", "vmid": 10003, "node": "node-1", "pool": "other", "tags": "nephos-managed"},
            {"type": "qemu", "vmid": 10005, "node": "node-1", "tags": "nephos-managed"},
            {"type": "qemu", "vmid": 100, "node": "node-1", "pool": "nephos", "tags": "nephos-managed"},
            {"type": "lxc", "vmid": 10006, "node": "node-1", "pool": "nephos", "tags": "nephos-managed"},
            {"type": "storage", "node": "node-1", "storage": "local"}
        ]),
    );
    let vms = f.client().list_vms().await.unwrap();
    let ids: Vec<u32> = vms.iter().map(|v| v.vmid).collect();
    assert_eq!(ids, [10001]);
}
