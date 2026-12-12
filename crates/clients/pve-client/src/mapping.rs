//! PCI and USB host resource mappings, read-only cluster-wide.
//!
//! `GET /cluster/pci` and `GET /cluster/usb` list which PCI/USB devices are
//! mapped to which Proxmox node. Nothing here mutates anything (DEV-01).
//! Entries without a device id or host are skipped instead of failing the
//! whole listing.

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

/// A mapped host resource: a PCI or USB device assigned to a Proxmox node.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct ResourceMapping {
    /// The mapping type: `pci` or `usb`, set from the listing endpoint.
    #[serde(default)]
    pub kind: ResourceKind,
    /// Proxmox device id, e.g. `pci_0000:06:00.0` or `usb0`.
    pub devid: String,
    /// The node/host the device is mapped to.
    pub host: String,
}

impl PveClient {
    /// `GET /cluster/pci`: PCI devices mapped to hosts, cluster-wide.
    ///
    /// Read-only: nothing is changed on Proxmox (DEV-01). Returned entries are
    /// tagged [`ResourceKind::Pci`]. Malformed entries are skipped, not fatal.
    pub async fn pci_mappings(&self) -> Result<Vec<ResourceMapping>> {
        self.resource_mappings(&["cluster", "pci"], ResourceKind::Pci)
            .await
    }

    /// `GET /cluster/usb`: USB devices mapped to hosts, cluster-wide.
    ///
    /// Read-only: nothing is changed on Proxmox (DEV-01). Returned entries are
    /// tagged [`ResourceKind::Usb`]. Malformed entries are skipped, not fatal.
    pub async fn usb_mappings(&self) -> Result<Vec<ResourceMapping>> {
        self.resource_mappings(&["cluster", "usb"], ResourceKind::Usb)
            .await
    }

    /// List mappings from one cluster-wide endpoint.
    ///
    /// The response array is parsed entry by entry: an entry without a device
    /// id or host is skipped with a debug log instead of failing the whole
    /// listing.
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
            let mut mapping: ResourceMapping = match serde_json::from_value(entry.clone()) {
                Ok(mapping) => mapping,
                Err(error) => {
                    debug!(error = %error, "skipping malformed resource mapping entry");
                    continue;
                }
            };
            if mapping.devid.is_empty() || mapping.host.is_empty() {
                debug!(
                    devid = ?mapping.devid,
                    host = ?mapping.host,
                    "skipping incomplete resource mapping entry"
                );
                continue;
            }
            mapping.kind = kind;
            mappings.push(mapping);
        }
        Ok(mappings)
    }
}
