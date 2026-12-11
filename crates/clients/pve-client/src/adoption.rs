//! Read-only discovery of QEMU adoption candidates in the Nephos pool.

use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::Value;

use crate::client::GuestKind;
use crate::guard::valid_name;
use crate::{Error, PveClient, Result};

const SOURCE_VMIDS: std::ops::RangeInclusive<u32> = 100..=999_999_999;

/// A source VM made available for adoption by moving it into the Nephos pool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdoptionCandidate {
    /// Source VMID, which can be below the Nephos allocation range.
    pub vmid: u32,
    pub name: Option<String>,
    pub node: String,
    /// Raw Proxmox status, such as `running` or `stopped`.
    pub status: String,
    /// Configured cores per socket, if set.
    pub cores: Option<u32>,
    /// Configured memory in MiB, if set.
    pub memory_mib: Option<u64>,
    /// Configured disk slots, including attached media and firmware volumes.
    pub disks: BTreeMap<String, String>,
    /// Configured NIC slots and their raw Proxmox values.
    pub nics: BTreeMap<String, String>,
}

#[derive(Deserialize)]
struct CandidateConfig {
    tags: Option<String>,
    name: Option<String>,
    cores: Option<u32>,
    memory: Option<Memory>,
    #[serde(flatten)]
    devices: BTreeMap<String, Value>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Memory {
    Mib(u64),
    Property(String),
}

impl Memory {
    fn mib(self) -> Result<u64> {
        match self {
            Self::Mib(value) => Ok(value),
            Self::Property(value) => value
                .strip_prefix("current=")
                .unwrap_or(&value)
                .parse()
                .map_err(|_| Error::Decode("invalid QEMU memory property".into())),
        }
    }
}

impl PveClient {
    /// List QEMU members of the configured pool that lack the Nephos tag.
    ///
    /// The fresh pool response scopes every guest read. This ISO-01
    /// exception applies only to discovery and grants no mutation access.
    pub async fn list_adoption_candidates(&self) -> Result<Vec<AdoptionCandidate>> {
        let mut candidates = Vec::new();
        for member in self.pool().await?.members {
            if member.kind != "qemu" {
                continue;
            }
            let vmid = member
                .vmid
                .filter(|id| SOURCE_VMIDS.contains(id))
                .ok_or_else(|| Error::Decode("QEMU pool member has no valid VMID".into()))?;
            let node = member
                .node
                .filter(|node| valid_name(node))
                .ok_or_else(|| Error::Decode(format!("pool member {vmid} has no valid node")))?;
            if let Some(candidate) = self.read_adoption_candidate(vmid, node).await? {
                candidates.push(candidate);
            }
        }
        Ok(candidates)
    }

    /// Read one untagged QEMU VM from a fresh lookup in the configured pool.
    ///
    /// Returns `None` for a non-member, a container or a VM with the Nephos
    /// tag. Only the selected QEMU member's config and status can be read.
    pub async fn get_adoption_candidate(&self, vmid: u32) -> Result<Option<AdoptionCandidate>> {
        if !SOURCE_VMIDS.contains(&vmid) {
            return Err(Error::Config(format!("invalid QEMU source VMID {vmid}")));
        }
        let Some(node) = self.pool_member_node(GuestKind::Vm, vmid).await? else {
            return Ok(None);
        };
        self.read_adoption_candidate(vmid, node).await
    }

    async fn read_adoption_candidate(
        &self,
        vmid: u32,
        node: String,
    ) -> Result<Option<AdoptionCandidate>> {
        let vmid_path = vmid.to_string();
        let config: CandidateConfig = self
            .get(&["nodes", &node, "qemu", &vmid_path, "config"], &[])
            .await?;
        if self.guard().has_tag(config.tags.as_deref().unwrap_or("")) {
            return Ok(None);
        }
        let status = self.guest_status(GuestKind::Vm, &node, vmid).await?;
        let mut disks = BTreeMap::new();
        let mut nics = BTreeMap::new();
        for (slot, value) in config.devices {
            let target = if numbered_slot(&slot, "net") {
                &mut nics
            } else if ["ide", "sata", "scsi", "virtio", "efidisk", "tpmstate"]
                .iter()
                .any(|bus| numbered_slot(&slot, bus))
            {
                &mut disks
            } else {
                continue;
            };
            let Value::String(value) = value else {
                return Err(Error::Decode(format!("invalid QEMU device {slot}")));
            };
            target.insert(slot, value);
        }
        Ok(Some(AdoptionCandidate {
            vmid,
            name: config.name.or(status.name),
            node,
            status: status.status,
            cores: config.cores,
            memory_mib: config.memory.map(Memory::mib).transpose()?,
            disks,
            nics,
        }))
    }
}

fn numbered_slot(key: &str, prefix: &str) -> bool {
    key.strip_prefix(prefix)
        .is_some_and(|index| !index.is_empty() && index.bytes().all(|byte| byte.is_ascii_digit()))
}
