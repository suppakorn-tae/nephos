//! The OS-disk rebuild calls on a nested Proxmox, with the pool-scoped CI token:
//! import the template's base boot volume over the boot disk, grow it, write the
//! cloud-init drive again and free only the old disk (IMG-12).

use std::panic::AssertUnwindSafe;

use futures::FutureExt;
use pve_client::{CloneRequest, PveClient, StorageVolume, VmConfigUpdate};

use super::{WAIT, client, env, vmid};

/// A free VMID of the 1900x pattern, used only by this test.
const TEST_VM: u32 = 19025;
const STORAGE: &str = "local-lvm";

async fn volumes(c: &PveClient) -> Vec<StorageVolume> {
    c.storage_content(&env("PVE_CONTRACT_NODE"), STORAGE, None)
        .await
        .expect("list the storage content")
}

async fn config_has_volume(c: &PveClient, volid: &str) -> bool {
    let vm = c.find_vm(TEST_VM).await.unwrap().expect("the test VM");
    vm.config
        .values()
        .filter_map(|v| v.as_str())
        .any(|v| v.split(',').next() == Some(volid))
}

async fn exercise(c: &PveClient) {
    let template = vmid("PVE_CONTRACT_TEMPLATE_VMID");
    let req = CloneRequest {
        source_vmid: template,
        new_vmid: TEST_VM,
        name: Some("contract-rebuild".into()),
        target_node: None,
        storage: Some(STORAGE.into()),
    };
    let upid = c.clone_vm(&req).await.unwrap().expect("clone starts");
    c.wait_task(&upid, WAIT).await.unwrap();

    // The VM of a real rebuild has a cloud-init drive and may have an unused
    // disk of its own, which the rebuild must not touch.
    c.set_vm_config(
        TEST_VM,
        &VmConfigUpdate::new()
            .set("ide2", format!("{STORAGE}:cloudinit"))
            .set("scsi1", format!("{STORAGE}:1")),
    )
    .await
    .unwrap();
    c.set_vm_config(TEST_VM, &VmConfigUpdate::new().delete("scsi1"))
        .await
        .unwrap();
    let config = c.find_vm(TEST_VM).await.unwrap().unwrap().config;
    let other_unused = config
        .iter()
        .find(|(k, _)| k.starts_with("unused"))
        .map(|(k, v)| (k.clone(), v.as_str().unwrap().to_owned()))
        .expect("the detached disk is an unused entry");
    let other_volid = other_unused.1.split(',').next().unwrap().to_owned();

    let old = c.boot_disk(TEST_VM).await.unwrap().expect("a boot disk");
    assert!(
        old.volid
            .starts_with(&format!("{STORAGE}:vm-{TEST_VM}-disk-"))
    );

    // The swap, as the provider sends it: import-from the template's base volume.
    let upid = c
        .replace_boot_disk(TEST_VM, &old.volid, template, STORAGE)
        .await
        .expect("Proxmox accepts import-from the template's base volume");
    if let Some(upid) = upid {
        c.wait_task(&upid, WAIT).await.unwrap();
    }
    let new = c.boot_disk(TEST_VM).await.unwrap().expect("a boot disk");
    assert_ne!(new.volid, old.volid, "the boot disk changed");
    assert_eq!(new.key, old.key);
    let vm = c.find_vm(TEST_VM).await.unwrap().unwrap();
    let unused: Vec<&str> = vm
        .config
        .iter()
        .filter(|(k, _)| k.starts_with("unused"))
        .filter_map(|(_, v)| v.as_str())
        .collect();
    assert!(
        unused
            .iter()
            .any(|v| v.split(',').next() == Some(&old.volid)),
        "the old disk is an unused entry: {unused:?}"
    );
    // A second swap with the same record sends nothing.
    assert!(
        c.replace_boot_disk(TEST_VM, &old.volid, template, STORAGE)
            .await
            .unwrap()
            .is_none()
    );

    // The resize the rebuild step uses: a relative size on the boot disk key.
    let before = volumes(c).await;
    let size = |all: &[StorageVolume]| {
        all.iter()
            .find(|v| v.volid == new.volid)
            .and_then(|v| v.size)
            .expect("the new disk is listed")
    };
    let grown = size(&before) + (1 << 30);
    c.set_vm_config(
        TEST_VM,
        &VmConfigUpdate::new().set(&new.key, format!("{},size=+1G", new.volid)),
    )
    .await
    .unwrap();
    let mut after = size(&volumes(c).await);
    for _ in 0..30 {
        if after >= grown {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        after = size(&volumes(c).await);
    }
    assert!(after >= grown, "the new disk grew: {after} < {grown}");

    c.regenerate_cloudinit(TEST_VM)
        .await
        .expect("the cloud-init drive is written again");

    // Cleanup frees the old volume only.
    let upid = c
        .delete_unused_volume(TEST_VM, &old.volid)
        .await
        .unwrap()
        .expect("a task frees the volume");
    c.wait_task(&upid, WAIT).await.unwrap();
    assert!(!config_has_volume(c, &old.volid).await);
    let listed = volumes(c).await;
    assert!(
        !listed.iter().any(|v| v.volid == old.volid),
        "the old volume is freed"
    );
    assert!(listed.iter().any(|v| v.volid == other_volid));
    assert!(listed.iter().any(|v| v.volid == new.volid));
    let vm = c.find_vm(TEST_VM).await.unwrap().unwrap();
    assert_eq!(
        vm.config.get(&other_unused.0).and_then(|v| v.as_str()),
        Some(other_unused.1.as_str()),
        "the other unused entry survives"
    );
    assert!(
        c.delete_unused_volume(TEST_VM, &old.volid)
            .await
            .unwrap()
            .is_none(),
        "a second cleanup does nothing"
    );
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
            eprintln!("rebuild contract cleanup: {error}");
        }
        std::panic::resume_unwind(panic);
    }
    destroy.expect("destroy the rebuild test VM");
}
