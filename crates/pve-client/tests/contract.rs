//! Contract tests against a nested Proxmox VE 9 (R-06). Run by the
//! `pve-contract` workflow; never against a real home-lab host.
//!
//! ```text
//! PVE_CONTRACT_URL=https://127.0.0.1:8006
//! PVE_CONTRACT_TOKEN_ID=nephos@pve!panel
//! PVE_CONTRACT_TOKEN_SECRET=<uuid>
//! PVE_CONTRACT_FINGERPRINT=<sha256 of the nested node's certificate>
//! PVE_CONTRACT_TEMPLATE_VMID=10000   # a tagged template in pool `nephos`
//! PVE_CONTRACT_NEW_VMID=19000        # a free VMID for the lifecycle test
//! cargo test -p pve-client --features contract --test contract
//! ```
#![cfg(feature = "contract")]

use std::time::Duration;

use pve_client::{
    CloneRequest, Config, Error, GuardViolation, PveClient, TlsTrust, VmConfigUpdate,
};

fn env(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("contract tests need {name}"))
}

fn client() -> PveClient {
    let mut cfg = Config::new(
        &env("PVE_CONTRACT_URL"),
        env("PVE_CONTRACT_TOKEN_ID"),
        env("PVE_CONTRACT_TOKEN_SECRET"),
    )
    .unwrap();
    cfg.trust = TlsTrust::Fingerprint(env("PVE_CONTRACT_FINGERPRINT"));
    PveClient::new(cfg).unwrap()
}

fn vmid(name: &str) -> u32 {
    env(name).parse().unwrap()
}

const WAIT: Duration = Duration::from_secs(300);

#[tokio::test]
async fn reads() {
    let c = client();
    assert!(c.version().await.unwrap().version.starts_with('9'));
    assert!(c.cluster_status().await.unwrap().quorate);
    assert!(!c.nodes().await.unwrap().is_empty());
    c.pool().await.unwrap();
    c.list_vms().await.unwrap();
}

#[tokio::test]
async fn guards_refuse_before_proxmox_is_asked() {
    let c = client();
    // node VMIDs below the range exist on any host; none of this may reach them
    for id in [100, 101, 9_999] {
        assert!(matches!(
            c.stop_vm(id).await,
            Err(Error::Guard(GuardViolation::VmidOutOfRange { .. }))
        ));
        assert!(matches!(
            c.delete_vm(id).await,
            Err(Error::Guard(GuardViolation::VmidOutOfRange { .. }))
        ));
    }
}

#[tokio::test]
async fn vm_lifecycle() {
    let c = client();
    let (template, new) = (
        vmid("PVE_CONTRACT_TEMPLATE_VMID"),
        vmid("PVE_CONTRACT_NEW_VMID"),
    );

    // start clean, so a previous failed run does not matter
    if let Some(upid) = c.delete_vm(new).await.unwrap() {
        c.wait_task(&upid, WAIT).await.unwrap();
    }

    let req = CloneRequest {
        source_vmid: template,
        new_vmid: new,
        name: Some("contract-test".into()),
        target_node: None,
        storage: None,
    };
    let upid = c.clone_vm(&req).await.unwrap().expect("clone starts");
    c.wait_task(&upid, WAIT).await.unwrap();
    assert_eq!(
        c.clone_vm(&req).await.unwrap(),
        None,
        "second clone is a no-op"
    );

    c.set_vm_config(
        new,
        &VmConfigUpdate::new().set("cores", 1).set("memory", 256),
    )
    .await
    .unwrap();
    assert!(c.add_vm_tag(new, "contract-test").await.unwrap());
    assert!(!c.add_vm_tag(new, "contract-test").await.unwrap());

    let upid = c.start_vm(new).await.unwrap().expect("start");
    c.wait_task(&upid, WAIT).await.unwrap();
    assert_eq!(c.start_vm(new).await.unwrap(), None);
    let upid = c.stop_vm(new).await.unwrap().expect("stop");
    c.wait_task(&upid, WAIT).await.unwrap();

    let upid = c.delete_vm(new).await.unwrap().expect("delete");
    c.wait_task(&upid, WAIT).await.unwrap();
    assert_eq!(c.delete_vm(new).await.unwrap(), None);
}
