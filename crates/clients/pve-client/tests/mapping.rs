//! PCI and USB resource mappings: read-only, parsed per node.

mod common;

use common::Fake;
use pve_client::{ResourceKind, ResourceMapping};
use serde_json::json;

fn pci(devid: &str, host: &str) -> ResourceMapping {
    ResourceMapping {
        kind: ResourceKind::Pci,
        devid: devid.to_owned(),
        host: host.to_owned(),
    }
}

fn usb(devid: &str, host: &str) -> ResourceMapping {
    ResourceMapping {
        kind: ResourceKind::Usb,
        devid: devid.to_owned(),
        host: host.to_owned(),
    }
}

#[tokio::test]
async fn pci_mappings_are_parsed_per_node() {
    let f = Fake::start().await;
    f.on(
        "GET",
        "/cluster/pci",
        json!([
            {"devid": "pci_0000:06:00.0", "host": "node-1"},
            {"devid": "pci_0000:02:00.0", "host": "node-2"},
            {"devid": "pci_0000:03:00.0", "host": "node-1"},
        ]),
    );
    let mappings = f.client().pci_mappings().await.unwrap();
    assert_eq!(
        mappings,
        vec![
            pci("pci_0000:06:00.0", "node-1"),
            pci("pci_0000:02:00.0", "node-2"),
            pci("pci_0000:03:00.0", "node-1"),
        ]
    );
    assert!(f.mutations().is_empty());
}

#[tokio::test]
async fn usb_mappings_are_parsed_per_node() {
    let f = Fake::start().await;
    f.on(
        "GET",
        "/cluster/usb",
        json!([
            {"devid": "usb0", "host": "node-1"},
            {"devid": "usb1", "host": "node-2"},
        ]),
    );
    let mappings = f.client().usb_mappings().await.unwrap();
    assert_eq!(mappings, vec![usb("usb0", "node-1"), usb("usb1", "node-2")]);
    assert!(f.mutations().is_empty());
}

#[tokio::test]
async fn empty_mappings_are_returned_empty() {
    let f = Fake::start().await;
    f.on("GET", "/cluster/pci", json!([]));
    f.on("GET", "/cluster/usb", json!([]));
    assert!(f.client().pci_mappings().await.unwrap().is_empty());
    assert!(f.client().usb_mappings().await.unwrap().is_empty());
    assert!(f.mutations().is_empty());
}

#[tokio::test]
async fn malformed_entries_are_skipped() {
    let f = Fake::start().await;
    f.on(
        "GET",
        "/cluster/pci",
        json!([
            {"devid": "pci_0000:06:00.0", "host": "node-1"},
            {"host": "node-2"},
            {"devid": "pci_0000:02:00.0"},
            "not an object",
            {"devid": "", "host": "node-1"},
            {"devid": "pci_0000:03:00.0", "host": "node-1"},
        ]),
    );
    let mappings = f.client().pci_mappings().await.unwrap();
    assert_eq!(
        mappings,
        vec![
            pci("pci_0000:06:00.0", "node-1"),
            pci("pci_0000:03:00.0", "node-1"),
        ]
    );
    assert!(f.mutations().is_empty());
}

#[tokio::test]
async fn listings_are_read_only_and_idempotent() {
    let f = Fake::start().await;
    f.on(
        "GET",
        "/cluster/pci",
        json!([{"devid": "pci_0000:06:00.0", "host": "node-1"}]),
    );
    let first = f.client().pci_mappings().await.unwrap();
    let second = f.client().pci_mappings().await.unwrap();
    assert_eq!(first, second);
    assert_eq!(f.requests().len(), 2);
    assert!(f.mutations().is_empty());
}
