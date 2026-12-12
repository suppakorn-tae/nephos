//! PCI and USB resource mappings: read-only, parsed per node.

mod common;

use common::Fake;
use pve_client::{ResourceKind, ResourceMapping};
use serde_json::json;

fn mapping(kind: ResourceKind, id: &str, node: &str) -> ResourceMapping {
    ResourceMapping {
        kind,
        id: id.to_owned(),
        node: node.to_owned(),
        description: None,
        digest: None,
    }
}

fn mapping_full(
    kind: ResourceKind,
    id: &str,
    node: &str,
    description: &str,
    digest: &str,
) -> ResourceMapping {
    ResourceMapping {
        kind,
        id: id.to_owned(),
        node: node.to_owned(),
        description: Some(description.to_owned()),
        digest: Some(digest.to_owned()),
    }
}

#[tokio::test]
async fn pci_mappings_are_parsed_per_node() {
    let f = Fake::start().await;
    f.on(
        "GET",
        "/cluster/mapping/pci",
        json!([
            {"id": "pci_0000:06:00.0", "map": ["node-1", "node-2"], "description": "GPU", "digest": "abc"},
            {"id": "pci_0000:02:00.0", "map": ["node-1"]},
        ]),
    );
    let mappings = f.client().pci_mappings().await.unwrap();
    assert_eq!(
        mappings,
        vec![
            mapping_full(
                ResourceKind::Pci,
                "pci_0000:06:00.0",
                "node-1",
                "GPU",
                "abc"
            ),
            mapping_full(
                ResourceKind::Pci,
                "pci_0000:06:00.0",
                "node-2",
                "GPU",
                "abc"
            ),
            mapping(ResourceKind::Pci, "pci_0000:02:00.0", "node-1"),
        ]
    );
    assert!(f.mutations().is_empty());
}

#[tokio::test]
async fn usb_mappings_are_parsed_per_node() {
    let f = Fake::start().await;
    f.on(
        "GET",
        "/cluster/mapping/usb",
        json!([
            {"id": "usb0", "map": ["node-1", "node-1", "node-2"]},
            {"id": "usb1", "map": ["node-2"]},
        ]),
    );
    let mappings = f.client().usb_mappings().await.unwrap();
    assert_eq!(
        mappings,
        vec![
            mapping(ResourceKind::Usb, "usb0", "node-1"),
            mapping(ResourceKind::Usb, "usb0", "node-1"),
            mapping(ResourceKind::Usb, "usb0", "node-2"),
            mapping(ResourceKind::Usb, "usb1", "node-2"),
        ]
    );
    assert!(f.mutations().is_empty());
}

#[tokio::test]
async fn empty_mappings_are_returned_empty() {
    let f = Fake::start().await;
    f.on("GET", "/cluster/mapping/pci", json!([]));
    f.on("GET", "/cluster/mapping/usb", json!([]));
    assert!(f.client().pci_mappings().await.unwrap().is_empty());
    assert!(f.client().usb_mappings().await.unwrap().is_empty());
    assert!(f.mutations().is_empty());
}

#[tokio::test]
async fn malformed_entries_are_skipped() {
    let f = Fake::start().await;
    f.on(
        "GET",
        "/cluster/mapping/pci",
        json!([
            {"id": "pci_0000:06:00.0", "map": ["node-1"]},
            {"map": ["node-2"]},
            {"id": "pci_0000:02:00.0"},
            "not an object",
            {"id": "", "map": ["node-1"]},
            {"id": "pci_0000:03:00.0", "map": []},
            {"id": "pci_0000:04:00.0", "map": [123, "node-1"]},
        ]),
    );
    let mappings = f.client().pci_mappings().await.unwrap();
    assert_eq!(
        mappings,
        vec![
            mapping(ResourceKind::Pci, "pci_0000:06:00.0", "node-1"),
            mapping(ResourceKind::Pci, "pci_0000:04:00.0", "node-1"),
        ]
    );
    assert!(f.mutations().is_empty());
}

#[tokio::test]
async fn listings_are_read_only_and_idempotent() {
    let f = Fake::start().await;
    f.on(
        "GET",
        "/cluster/mapping/pci",
        json!([{"id": "pci_0000:06:00.0", "map": ["node-1"]}]),
    );
    let first = f.client().pci_mappings().await.unwrap();
    let second = f.client().pci_mappings().await.unwrap();
    assert_eq!(first, second);
    assert_eq!(f.requests().len(), 2);
    assert!(f.mutations().is_empty());
}
