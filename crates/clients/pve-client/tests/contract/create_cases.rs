//! The create path's boot-disk grow on a nested Proxmox, with the pool-scoped
//! CI token: the relative `size=+NG` config value the create step used to send
//! (its result is logged), then the absolute resize call it sends now.

use std::panic::AssertUnwindSafe;

use futures::FutureExt;
use pve_client::{CloneRequest, PveClient, StorageVolume, VmConfigUpdate};

use super::{WAIT, client, env, vmid};

/// A free VMID of the 190xx pattern, used only by this test.
const TEST_VM: u32 = 19026;
const STORAGE: &str = "local-lvm";

async fn disk_gib(c: &PveClient, volid: &str) -> u64 {
    let volumes: Vec<StorageVolume> = c
        .storage_content(&env("PVE_CONTRACT_NODE"), STORAGE, None)
        .await
        .expect("list the storage content");
    volumes
        .iter()
        .find(|v| v.volid == volid)
        .and_then(|v| v.size)
        .expect("the boot disk is listed")
        .div_ceil(1 << 30)
}

async fn exercise(c: &PveClient) {
    let req = CloneRequest {
        source_vmid: vmid("PVE_CONTRACT_TEMPLATE_VMID"),
        new_vmid: TEST_VM,
        name: Some("contract-create-grow".into()),
        target_node: None,
        storage: Some(STORAGE.into()),
    };
    let upid = c.clone_vm(&req).await.unwrap().expect("clone starts");
    c.wait_task(&upid, WAIT).await.unwrap();

    let boot = c.boot_disk(TEST_VM).await.unwrap().expect("a boot disk");
    let template_gib = disk_gib(c, &boot.volid).await;

    // What `configure.rs` sent before: the relative size in the config write.
    let relative = format!("{},size=+1G", boot.volid);
    let result = c
        .set_vm_config(TEST_VM, &VmConfigUpdate::new().set(&boot.key, &relative))
        .await;
    eprintln!("create grow contract: config write `{relative}` -> {result:?}");
    let current_gib = disk_gib(c, &boot.volid).await;
    eprintln!("create grow contract: template disk {template_gib} GiB, now {current_gib} GiB");

    // What the create step sends now: the resize call, to the absolute size.
    let target_gib = current_gib + 1;
    if let Some(upid) = c
        .resize_boot_disk(TEST_VM, &boot.key, u32::try_from(target_gib).unwrap())
        .await
        .expect("Proxmox accepts the resize")
    {
        c.wait_task(&upid, WAIT).await.unwrap();
    }
    assert_eq!(disk_gib(c, &boot.volid).await, target_gib);
    eprintln!("create grow contract: resize to {target_gib} GiB accepted");
}

pub(super) async fn run() {
    let c = client();
    // start clean, so a previous failed run does not matter
    if let Some(upid) = c.delete_vm(TEST_VM).await.unwrap() {
        c.wait_task(&upid, WAIT).await.unwrap();
    }
    let outcome = AssertUnwindSafe(exercise(&c)).catch_unwind().await;
    // always destroy the test VM, with its disks
    let destroy = async {
        if let Some(upid) = c.delete_vm(TEST_VM).await? {
            c.wait_task(&upid, WAIT).await?;
        }
        Ok::<_, pve_client::Error>(())
    }
    .await;
    if let Err(panic) = outcome {
        if let Err(error) = destroy {
            eprintln!("create grow contract cleanup: {error}");
        }
        std::panic::resume_unwind(panic);
    }
    destroy.expect("destroy the create-grow test VM");
}
