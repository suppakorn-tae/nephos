//! Contract test for the console WebSocket (VM-07) against a nested Proxmox
//! VE 9 (R-06): open a console on a Nephos test VM through the guard and
//! read at least one frame. Run by the `pve-contract` workflow; never
//! against a real home-lab host.
//!
//! Same `PVE_CONTRACT_*` environment as `tests/contract.rs` (kept in a
//! separate file because that one is over 400 lines):
//!
//! ```text
//! PVE_CONTRACT_URL=https://127.0.0.1:8006
//! PVE_CONTRACT_TOKEN_ID=nephos@pve!panel
//! PVE_CONTRACT_TOKEN_SECRET=<uuid>
//! PVE_CONTRACT_FINGERPRINT=<sha256 of the nested node's certificate>
//! PVE_CONTRACT_TEMPLATE_VMID=10000
//! PVE_CONTRACT_NEW_VMID=19000
//! cargo test -p pve-client --features contract --test contract_console
//! ```
#![cfg(feature = "contract")]

use std::time::{Duration, Instant};

use futures::StreamExt;
use pve_client::{CloneRequest, Config, Error, PveClient, Result, TlsTrust};

fn env(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("contract tests need {name}"))
}

/// The same setup as `tests/contract.rs`: the nested node's fingerprint, a
/// token with `VM.Console` and pool access, the tagged template.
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

/// Opens the console of a Nephos test VM and reads the first frame: the VNC
/// protocol banner the node's VNC server sends once the WebSocket is up.
///
/// Reuses `PVE_CONTRACT_NEW_VMID` (the lifecycle test's VMID): the contract
/// binaries run one after another and every test starts clean and deletes
/// what it created, so there is no overlap.
#[tokio::test]
async fn console_opens_on_a_nephos_vm_and_reads_a_frame() {
    let c = client();
    let (template, vmid) = (
        vmid("PVE_CONTRACT_TEMPLATE_VMID"),
        vmid("PVE_CONTRACT_NEW_VMID"),
    );

    // start clean, so a previous failed run does not matter
    if let Some(upid) = c.delete_vm(vmid).await.unwrap() {
        c.wait_task(&upid, WAIT).await.unwrap();
    }
    let req = CloneRequest {
        source_vmid: template,
        new_vmid: vmid,
        name: Some("console-contract".into()),
        target_node: None,
        storage: None,
    };
    let upid = c.clone_vm(&req).await.unwrap().expect("clone starts");
    c.wait_task(&upid, WAIT).await.unwrap();
    if let Some(upid) = c.start_vm(vmid).await.unwrap() {
        c.wait_task(&upid, WAIT).await.unwrap();
    }

    // The VNC server comes up right after the start task; the first frame
    // may take a moment, so retry briefly instead of racing it.
    let deadline = Instant::now() + Duration::from_secs(90);
    let frame = loop {
        match read_first_frame(&c, vmid).await {
            Ok(frame) => break frame,
            Err(e) if Instant::now() < deadline => {
                eprintln!("console not ready yet: {e}");
                tokio::time::sleep(Duration::from_secs(3)).await;
            }
            Err(e) => panic!("the console never delivered a frame: {e}"),
        }
    };
    assert!(!frame.is_empty(), "the first console frame was empty");

    // leave nothing behind
    let upid = c.stop_vm(vmid).await.unwrap().expect("stop");
    c.wait_task(&upid, WAIT).await.unwrap();
    let upid = c.delete_vm(vmid).await.unwrap().expect("delete");
    c.wait_task(&upid, WAIT).await.unwrap();
}

/// One attempt: a ticket (guard first, inside the client), the guarded
/// `open_console`, and the first frame within a bounded time.
async fn read_first_frame(c: &PveClient, vmid: u32) -> Result<Vec<u8>> {
    let ticket = c.vnc_ticket(vmid).await?;
    let mut socket = c.open_console(vmid, &ticket).await?;
    let frame = tokio::time::timeout(Duration::from_secs(20), socket.next())
        .await
        .map_err(|_| Error::Console("no frame within 20s".into()))?
        .ok_or_else(|| Error::Console("the console closed before a frame".into()))?
        .map_err(|e| Error::Console(e.to_string()))?;
    Ok(frame)
}
