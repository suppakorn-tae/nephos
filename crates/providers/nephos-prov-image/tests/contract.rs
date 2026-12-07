//! Test-boot contract checks against a nested Proxmox VE 9 (R-06). Run by
//! the `pve-contract` workflow (label `needs-pve`); never against a real
//! home-lab host.
//!
//! ```text
//! PVE_CONTRACT_URL=https://127.0.0.1:8006
//! PVE_CONTRACT_TOKEN_ID=nephos@pve!panel
//! PVE_CONTRACT_TOKEN_SECRET=<uuid>
//! PVE_CONTRACT_FINGERPRINT=<sha256 of the nested node's certificate>
//! PVE_CONTRACT_TEMPLATE_VMID=10000    # a tagged template in pool `nephos`
//! PVE_CONTRACT_TESTBOOT_VMID=19010    # a free VMID for the test-boot VM
//! cargo test -p nephos-prov-image --features contract --test contract
//! ```
//!
//! The nested template has an empty disk and no guest OS by design (see
//! `ci/pve/README.md`), so its clones boot into nothing the guest can boot:
//! the agent stays silent and the expected label is *Basic*. The lifecycle
//! itself — clone, configure, start, observe, and the cleanup that removes
//! the test VM again — must pass for real, and twice (ARC-03).
#![cfg(feature = "contract")]

use std::time::Duration;

use nephos_prov_image::builds::TestResult;
use nephos_prov_image::testboot::{Error, PveOps, TestBoot, TestBootConfig, TestBootRequest};
use pve_client::{Config, GuardViolation, PveClient, TlsTrust};

fn env(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("contract tests need {name}"))
}

/// An optional environment value. Tests that need extra provisioning (here:
/// a second free VMID for the test VM) skip with a message until
/// `ci/pve/provision.sh` provides it.
fn env_opt(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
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

/// The agent of the nested template cannot answer (no guest OS), so the
/// probe is short; the rest uses the production-shaped defaults.
fn config() -> TestBootConfig {
    TestBootConfig {
        agent_deadline: Duration::from_secs(25),
        cloudinit_deadline: Duration::from_secs(5),
        ..Default::default()
    }
}

fn request(test_vmid: u32) -> TestBootRequest {
    TestBootRequest {
        template_vmid: vmid("PVE_CONTRACT_TEMPLATE_VMID"),
        vmid: test_vmid,
        name: format!("nephos-test-boot-{test_vmid}"),
        distro: "ubuntu".to_owned(),
    }
}

/// Remove a leftover test VM from a previous interrupted run, so the
/// contract check starts from a known state (the delete is retry-safe).
async fn remove_leftover(client: &PveClient, vmid: u32) {
    let wait = Duration::from_secs(120);
    if let Some(upid) = client.stop_vm(vmid).await.unwrap() {
        client.wait_task(&upid, wait).await.unwrap();
    }
    if let Some(upid) = client.delete_vm(vmid).await.unwrap() {
        client.wait_task(&upid, wait).await.unwrap();
    }
}

#[tokio::test]
async fn test_boot_labels_and_cleans_up_after_itself() {
    let Some(raw) = env_opt("PVE_CONTRACT_TESTBOOT_VMID") else {
        eprintln!("skip: set PVE_CONTRACT_TESTBOOT_VMID to a free VMID for the test-boot VM");
        return;
    };
    let vmid: u32 = raw
        .parse()
        .unwrap_or_else(|_| panic!("PVE_CONTRACT_TESTBOOT_VMID must be a VMID"));
    let client = client();
    let ops = PveOps::new(client.clone());
    remove_leftover(&client, vmid).await;

    // One test boot: clone the template, configure, start, observe.
    let first = TestBoot::run_steps(&ops, &config(), &request(vmid))
        .await
        .expect("the test boot runs through");
    // No guest OS means no agent: the honest label of the nested fixture is
    // Basic (boots, console works). A Full label is only accepted when both
    // the agent really answered and cloud-init really reported done.
    assert!(
        matches!(first.label, TestResult::Basic | TestResult::Full),
        "the nested template must at least boot to a working console, got {:?}",
        first.label
    );
    assert!(
        first.signals.booted,
        "the clone reached the running power state"
    );
    assert!(first.signals.console, "a console ticket was issued");
    if first.label == TestResult::Basic {
        assert!(
            !(first.signals.agent && first.signals.cloud_init),
            "Basic while both answered would be a mislabel"
        );
    }
    // The accepted criterion: after itself, the test VM is gone. Not from
    // the recorded calls — from Proxmox itself.
    assert!(
        client.find_vm(vmid).await.unwrap().is_none(),
        "the test boot left the test VM behind"
    );

    // ARC-03: run the whole boot again for the same VMID. Everything is
    // freshly created this time (the cleanup removed the previous one), and
    // the label says the same as before.
    let second = TestBoot::run_steps(&ops, &config(), &request(vmid))
        .await
        .expect("the second run runs through");
    assert_eq!(second.label, first.label, "the second run says the same");
    assert!(
        client.find_vm(vmid).await.unwrap().is_none(),
        "the second run left a VM behind"
    );
}

#[tokio::test]
async fn test_boot_refuses_a_vmid_below_the_floor_before_touching_proxmox() {
    // ISO-01: the guard stops the boot before any VM is created.
    let ops = PveOps::new(client());
    let req = request(9_999);
    let Err(error) = TestBoot::run_steps(&ops, &config(), &req).await else {
        panic!("a VMID below the floor must be refused");
    };
    assert!(
        matches!(
            error,
            Error::Pve(pve_client::Error::Guard(
                GuardViolation::VmidOutOfRange { .. }
            ))
        ),
        "{error:?}"
    );
}
