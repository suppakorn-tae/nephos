//! PCI and USB host resource mappings, read-only cluster-wide.
//!
//! `GET /cluster/mapping/pci` and `GET /cluster/mapping/usb` list which PCI/USB
//! devices are mapped to which Proxmox nodes. Nothing here mutates anything
//! (DEV-01). A mapping's `map[]` lists the nodes it is mapped to; each node is
//! expanded into one [`ResourceMapping`]. Entries without a device id or a
//! usable node map are skipped instead of failing the whole listing.

use serde::Deserialize;
use serde_json::Value;
use tracing::debug;

use crate::client::PveClient;
use crate::error::Result;

/// Kind of mapped resource.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ResourceKind {
    /// A PCI(e) host device.
    #[default]
    Pci,
    /// A USB host device.
    Usb,
}

/// A mapped host resource: one PCI/USB device assigned to one Proxmox node.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct ResourceMapping {
    /// The mapping type: `pci` or `usb`, set from the listing endpoint.
    #[serde(default)]
    pub kind: ResourceKind,
    /// Proxmox device id, e.g. `pci_0000:06:00.0` or `usb0`.
    pub id: String,
    /// The node/host the device is mapped to.
    pub node: String,
    /// Optional description of the mapping.
    #[serde(default)]
    pub description: Option<String>,
    /// Optional digest of the mapping config.
    #[serde(default)]
    pub digest: Option<String>,
}

impl PveClient {
    /// `GET /cluster/mapping/pci`: PCI devices mapped to hosts, cluster-wide.
    ///
    /// Read-only: nothing is changed on Proxmox (DEV-01). Returned entries are
    /// tagged [`ResourceKind::Pci`]. Malformed entries are skipped, not fatal.
    pub async fn pci_mappings(&self) -> Result<Vec<ResourceMapping>> {
        self.resource_mappings(&["cluster", "mapping", "pci"], ResourceKind::Pci)
            .await
    }

    /// `GET /cluster/mapping/usb`: USB devices mapped to hosts, cluster-wide.
    ///
    /// Read-only: nothing is changed on Proxmox (DEV-01). Returned entries are
    /// tagged [`ResourceKind::Usb`]. Malformed entries are skipped, not fatal.
    pub async fn usb_mappings(&self) -> Result<Vec<ResourceMapping>> {
        self.resource_mappings(&["cluster", "mapping", "usb"], ResourceKind::Usb)
            .await
    }

    /// List mappings from one cluster-wide endpoint.
    ///
    /// Each entry has the shape `{ id, map: [<node names>], description?,
    /// digest? }`. `map[]` is expanded to one [`ResourceMapping`] per node.
    async fn resource_mappings(
        &self,
        path: &[&str],
        kind: ResourceKind,
    ) -> Result<Vec<ResourceMapping>> {
        let data: Value = self.get(path, &[]).await?;
        let Some(list) = data.as_array() else {
            return Ok(Vec::new());
        };
        let mut mappings = Vec::with_capacity(list.len());
        for entry in list {
            let Some(id) = entry.get("id").and_then(Value::as_str) else {
                debug!("skipping resource mapping entry without an id");
                continue;
            };
            if id.is_empty() {
                debug!("skipping resource mapping entry with an empty id");
                continue;
            }
            let Some(nodes) = entry.get("map").and_then(Value::as_array) else {
                debug!(id, "skipping resource mapping entry without a node map");
                continue;
            };
            let description = entry
                .get("description")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            let digest = entry
                .get("digest")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            for node in nodes {
                let Some(node) = node.as_str() else {
                    debug!(id, "skipping non-string node in mapping map");
                    continue;
                };
                if node.is_empty() {
                    continue;
                }
                mappings.push(ResourceMapping {
                    kind,
                    id: id.to_owned(),
                    node: node.to_owned(),
                    description: description.clone(),
                    digest: digest.clone(),
                });
            }
        }
        Ok(mappings)
    }
}
