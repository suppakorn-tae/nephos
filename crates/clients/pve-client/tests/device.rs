//! Device attach/detach tests against the fake Proxmox server.
//!
//! The fake server logs every request, so a refused call can be proven to
//! have sent nothing mutating. It does not mutate the stored config, so
//! idempotency is tested by pre-populating the config.

mod common;

use common::Fake;
use pve_client::{Error, ResourceKind, ResourceMapping};

fn mapping(id: &str, node: &str, kind: ResourceKind) -> ResourceMapping {
    ResourceMapping {
        kind,
        id: id.to_owned(),
        node: node.to_owned(),
        description: None,
        digest: None,
    }
}

/// The URL-encoded form value Proxmox receives for `mapping=<mapping-id>`.
fn form_value(id: &str) -> String {
    // reqwest sends `application/x-www-form-urlencoded`: `=` -> `%3D`,
    // `:` -> `%3A`.
    format!("mapping%3D{}", id.replace(':', "%3A"))
}

/// A stopped Nephos VM (10001) on node-1 whose config has no device yet, with
/// a PCI and a USB mapping, both on node-1. The VM's config accepts the
/// `PUT .../config` change.
async fn stopped_world() -> (Fake, u32, ResourceMapping, ResourceMapping) {
    let f = Fake::start().await;
    let vmid = 10_001;
    let pci = mapping("pci_0000:06:00.0", "node-1", ResourceKind::Pci);
    let usb = mapping("usb0", "node-1", ResourceKind::Usb);
    f.vm(vmid, Some("nephos-managed"), false).pool(&[vmid]).on(
        "PUT",
        &format!("/nodes/node-1/qemu/{vmid}/config"),
        serde_json::json!(true),
    );
    (f, vmid, pci, usb)
}

/// The same VM, but its config already carries `hostpci0 = mapping=...` for
/// the PCI mapping, so attaching it again is a no-op. Detaching it sends the
/// `PUT .../config` change.
async fn already_attached_world() -> (Fake, u32, ResourceMapping) {
    let f = Fake::start().await;
    let vmid = 10_001;
    let pci = mapping("pci_0000:06:00.0", "node-1", ResourceKind::Pci);
    let mut config = serde_json::json!({"name": "vm-10001", "cores": 2, "tags": "nephos-managed"});
    config["hostpci0"] = serde_json::json!(format!("mapping={}", pci.id));
    f.on("GET", &format!("/nodes/node-1/qemu/{vmid}/config"), config)
        .on(
            "GET",
            &format!("/nodes/node-1/qemu/{vmid}/status/current"),
            serde_json::json!({"status": "stopped", "qmpstatus": "stopped", "uptime": None::<u64>}),
        )
        .on(
            "PUT",
            &format!("/nodes/node-1/qemu/{vmid}/config"),
            serde_json::json!(true),
        )
        .pool(&[vmid]);
    (f, vmid, pci)
}

#[tokio::test]
async fn attach_on_stopped_vm_succeeds() {
    let (f, vmid, pci, _) = stopped_world().await;
    let c = f.client();
    assert!(c.attach_device(vmid, &pci).await.unwrap());
    let puts = f.mutations();
    assert_eq!(puts.len(), 1, "{:?}", puts);
    // The real Proxmox contract: `hostpci<n>` accepts `mapping=<mapping-id>`.
    assert!(
        puts[0]
            .body
            .contains(&format!("hostpci0={}", form_value("pci_0000:06:00.0"))),
        "{}",
        puts[0].body
    );
}

#[tokio::test]
async fn attach_on_running_vm_is_refused() {
    let f = Fake::start().await;
    let vmid = 10_001;
    let pci = mapping("pci_0000:06:00.0", "node-1", ResourceKind::Pci);
    f.vm(vmid, Some("nephos-managed"), true).pool(&[vmid]);
    let c = f.client();
    let err = c.attach_device(vmid, &pci).await.unwrap_err();
    assert!(matches!(err, Error::Config(_)), "{err:?}");
    // Proxmox requires the VM stopped: nothing mutating was sent.
    assert!(f.mutations().is_empty(), "{:?}", f.mutations());
}

#[tokio::test]
async fn device_host_constrains_the_vm() {
    let f = Fake::start().await;
    let vmid = 10_001;
    // The VM runs on node-1 but the device is mapped to node-2: a device pins
    // its VM to its host, so the attach is refused.
    let pci = mapping("pci_0000:06:00.0", "node-2", ResourceKind::Pci);
    f.vm(vmid, Some("nephos-managed"), false).pool(&[vmid]);
    let c = f.client();
    let err = c.attach_device(vmid, &pci).await.unwrap_err();
    assert!(matches!(err, Error::Config(_)), "{err:?}");
    assert!(f.mutations().is_empty(), "{:?}", f.mutations());
}

#[tokio::test]
async fn attach_already_attached_is_a_noop() {
    let (f, vmid, pci) = already_attached_world().await;
    let c = f.client();
    assert!(!c.attach_device(vmid, &pci).await.unwrap()); // idempotent
    assert!(f.mutations().is_empty(), "{:?}", f.mutations());
}

#[tokio::test]
async fn attach_is_idempotent_and_uses_free_slots() {
    let (f, vmid, pci, usb) = stopped_world().await;
    let c = f.client();
    assert!(c.attach_device(vmid, &pci).await.unwrap());
    assert!(c.attach_device(vmid, &usb).await.unwrap());
    let puts = f.mutations();
    assert_eq!(puts.len(), 2, "{:?}", puts);
    assert!(
        puts[0]
            .body
            .contains(&format!("hostpci0={}", form_value("pci_0000:06:00.0"))),
        "{}",
        puts[0].body
    );
    assert!(
        puts[1]
            .body
            .contains(&format!("usb0={}", form_value("usb0"))),
        "{}",
        puts[1].body
    );
}

#[tokio::test]
async fn detach_removes_the_device() {
    let (f, vmid, pci) = already_attached_world().await;
    let c = f.client();
    assert!(c.detach_device(vmid, &pci).await.unwrap());
    let puts = f.mutations();
    assert_eq!(puts.len(), 1, "{:?}", puts);
    assert!(puts[0].body.contains("delete=hostpci0"), "{}", puts[0].body);
}

#[tokio::test]
async fn detach_not_attached_is_a_noop() {
    let (f, vmid, pci, _) = stopped_world().await;
    let c = f.client();
    assert!(!c.detach_device(vmid, &pci).await.unwrap());
    assert!(f.mutations().is_empty(), "{:?}", f.mutations());
}

#[tokio::test]
async fn detach_on_running_vm_is_refused() {
    let f = Fake::start().await;
    let vmid = 10_001;
    let pci = mapping("pci_0000:06:00.0", "node-1", ResourceKind::Pci);
    f.vm(vmid, Some("nephos-managed"), true).pool(&[vmid]);
    let c = f.client();
    let err = c.detach_device(vmid, &pci).await.unwrap_err();
    assert!(matches!(err, Error::Config(_)), "{err:?}");
    assert!(f.mutations().is_empty(), "{:?}", f.mutations());
}

#[tokio::test]
async fn non_nephos_vm_is_refused_before_any_mutation() {
    let f = Fake::start().await;
    let vmid = 10_002;
    let pci = mapping("pci_0000:06:00.0", "node-1", ResourceKind::Pci);
    f.vm(vmid, Some("web"), false).pool(&[vmid]);
    let c = f.client();
    let err = c.attach_device(vmid, &pci).await.unwrap_err();
    assert!(matches!(err, Error::Guard(_)), "{err:?}");
    assert!(f.mutations().is_empty(), "{:?}", f.mutations());
}
