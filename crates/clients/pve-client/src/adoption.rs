//! Discovery and guarded full cloning of QEMU adoption candidates.

use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::Value;

use crate::client::{GuestKind, upid_from};
use crate::guard::{parse_tags, valid_name};
use crate::types::Vm;
use crate::{Error, GuardViolation, PveClient, Result, Upid, VmidOccupancy};
use reqwest::Method;

mod prepare;
mod retire;
pub use prepare::AdoptionNetwork;
pub use retire::ConfirmedAdoptionSource;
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
    /// Configured vCPU capacity across all sockets for admission accounting.
    pub vcpu: Option<u32>,
    /// Configured memory in MiB, if set.
    pub memory_mib: Option<u64>,
    /// Configured disk slots, including attached media and firmware volumes.
    pub disks: BTreeMap<String, String>,
    /// Configured NIC slots and their raw Proxmox values.
    pub nics: BTreeMap<String, String>,
    /// Stable SMBIOS UUID and reviewed configuration digest, when available.
    pub identity: Option<AdoptionSourceIdentity>,
}

/// Identity recorded from a candidate before admission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdoptionSourceIdentity {
    pub smbios_uuid: uuid::Uuid,
    pub config_digest: String,
}

/// Destination identifiers to record immediately after the clone task succeeds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdoptionCopyIdentity {
    pub smbios_uuid: uuid::Uuid,
    pub vmgenid: uuid::Uuid,
}

/// A reserved destination and the identity reviewed when adopting a source.
#[derive(Debug, Clone)]
pub struct AdoptionCloneRequest {
    /// Persisted unique identifier of this adoption.
    pub adoption_id: uuid::Uuid,
    pub source_vmid: u32,
    pub source_identity: AdoptionSourceIdentity,
    pub new_vmid: u32,
    /// Unique temporary name derived from the adoption operation.
    pub name: String,
}

#[derive(Deserialize)]
struct CandidateConfig {
    tags: Option<String>,
    name: Option<String>,
    cores: Option<u32>,
    sockets: Option<u32>,
    memory: Option<Memory>,
    smbios1: Option<String>,
    digest: Option<String>,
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
    /// Submit a full copy only after fresh eligibility, identity and vacancy checks.
    /// An uncertain submission must be resolved using task provenance, not retried blindly.
    pub async fn clone_adoption_source(&self, req: &AdoptionCloneRequest) -> Result<Upid> {
        self.guard().check_vmid(req.new_vmid)?;
        if !SOURCE_VMIDS.contains(&req.new_vmid)
            || !valid_name(&req.name)
            || req.adoption_id.is_nil()
            || req.source_vmid == req.new_vmid
        {
            return Err(Error::Config("invalid adoption destination or name".into()));
        }
        let refuse = |vmid: u32, why: &str| GuardViolation::NotOwned {
            kind: "adoption VM",
            id: vmid.to_string(),
            why: why.into(),
        };
        let candidate = self
            .get_adoption_candidate(req.source_vmid)
            .await?
            .ok_or_else(|| {
                refuse(
                    req.source_vmid,
                    "source is missing, tagged, or outside the pool",
                )
            })?;
        if candidate.identity.as_ref() != Some(&req.source_identity) {
            return Err(refuse(req.source_vmid, "source identity or configuration changed").into());
        }
        if self
            .vmid_occupancy(req.new_vmid)
            .await
            .map_err(|_| refuse(req.new_vmid, "destination occupancy is unknown"))?
            != VmidOccupancy::Free
        {
            return Err(refuse(req.new_vmid, "destination VMID is occupied").into());
        }
        let form = [
            ("newid", req.new_vmid.to_string()),
            ("full", "1".into()),
            ("pool", self.guard().pool().to_owned()),
            ("name", req.name.clone()),
            (
                "description",
                format!("nephos-adoption:{}", req.adoption_id),
            ),
        ];
        let result = self
            .send(
                Method::POST,
                &[
                    "nodes",
                    &candidate.node,
                    "qemu",
                    &req.source_vmid.to_string(),
                    "clone",
                ],
                &[],
                &form,
            )
            .await?;
        upid_from(&result)
    }

    /// Observe the destination as soon as the clone task finishes successfully.
    /// Persist this identity before finalizing and reuse it on every retry.
    pub async fn observe_adoption_copy(
        &self,
        req: &AdoptionCloneRequest,
        upid: &Upid,
    ) -> Result<AdoptionCopyIdentity> {
        let (_, identity) = self.read_adoption_copy(req, upid).await?;
        Ok(identity)
    }

    /// Finalize only the copy with the identity recorded after the clone task.
    pub async fn finish_adoption_clone(
        &self,
        req: &AdoptionCloneRequest,
        upid: &Upid,
        identity: &AdoptionCopyIdentity,
    ) -> Result<()> {
        let (vm, current) = self.read_adoption_copy(req, upid).await?;
        if &current != identity {
            return Err(refuse_copy(vm.vmid, "destination identifiers changed"));
        }
        let merged = if self.guard().has_tag(&vm.tags) {
            vm.tags.clone()
        } else {
            parse_tags(&vm.tags)
                .chain([self.guard().tag()])
                .collect::<Vec<_>>()
                .join(";")
        };
        self.put_config(
            &vm,
            &crate::client::VmConfigUpdate::new()
                .set("tags", merged)
                .set("description", ""),
        )
        .await
    }

    /// Delete a stopped adoption copy with the exact marker and recorded identities.
    pub async fn delete_adoption_copy(
        &self,
        req: &AdoptionCloneRequest,
        upid: &Upid,
        identity: &AdoptionCopyIdentity,
    ) -> Result<Upid> {
        let vm = self.checked_rollback_copy(req, upid, identity).await?;
        if !matches!(
            self.adoption_power(&vm.node, vm.vmid).await?,
            retire::AdoptionPower::Stopped
        ) {
            return Err(refuse_copy(vm.vmid, "copy is not stopped"));
        }
        let current = self.checked_rollback_copy(req, upid, identity).await?;
        if vm.node != current.node {
            return Err(refuse_copy(vm.vmid, "copy moved during the power check"));
        }
        self.purge_adoption_guest(&current.node, current.vmid).await
    }

    async fn read_adoption_copy(
        &self,
        req: &AdoptionCloneRequest,
        upid: &Upid,
    ) -> Result<(Vm, AdoptionCopyIdentity)> {
        let (vm, identity) = self.read_copy_configuration(req, upid).await?;
        if vm
            .config
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            != format!("nephos-adoption:{}", req.adoption_id)
            || vm.config.get("name").and_then(Value::as_str) != Some(&req.name)
        {
            return Err(refuse_copy(vm.vmid, "destination identity does not match"));
        }
        Ok((vm, identity))
    }

    /// Rewire a stopped copy after checking the task, marker and recorded identity.
    /// Returns whether the marker still needs finalizing. A finalized copy is read-only.
    pub async fn configure_adoption_copy(
        &self,
        req: &AdoptionCloneRequest,
        upid: &Upid,
        identity: &AdoptionCopyIdentity,
        network: &AdoptionNetwork<'_>,
    ) -> Result<bool> {
        self.prepare_copy(req, upid, identity, network, true).await
    }

    /// Verify the final network, stopped state and ownership without writing.
    pub async fn verify_prepared_adoption_copy(
        &self,
        req: &AdoptionCloneRequest,
        upid: &Upid,
        identity: &AdoptionCopyIdentity,
        network: &AdoptionNetwork<'_>,
    ) -> Result<()> {
        if self
            .prepare_copy(req, upid, identity, network, false)
            .await?
        {
            return Err(refuse_copy(
                req.new_vmid,
                "destination still has its adoption marker",
            ));
        }
        Ok(())
    }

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
            .get(
                &["nodes", &node, "qemu", &vmid_path, "config"],
                &[("current", "1".into())],
            )
            .await?;
        if self.guard().has_tag(config.tags.as_deref().unwrap_or("")) {
            return Ok(None);
        }
        let identity = source_identity(config.smbios1.as_deref(), config.digest.as_deref());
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
            vcpu: config
                .cores
                .and_then(|cores| cores.checked_mul(config.sockets.unwrap_or(1))),
            memory_mib: config.memory.map(Memory::mib).transpose()?,
            disks,
            nics,
            identity,
        }))
    }
}

fn refuse_copy(vmid: u32, why: &str) -> Error {
    GuardViolation::NotOwned {
        kind: "adoption VM",
        id: vmid.to_string(),
        why: why.into(),
    }
    .into()
}

fn smbios_uuid(smbios: &str) -> Option<uuid::Uuid> {
    let mut uuids = smbios
        .split(',')
        .filter_map(|part| part.strip_prefix("uuid="));
    let id = uuid::Uuid::parse_str(uuids.next()?).ok()?;
    (!id.is_nil() && uuids.next().is_none()).then_some(id)
}

fn source_identity(smbios: Option<&str>, digest: Option<&str>) -> Option<AdoptionSourceIdentity> {
    let smbios_uuid = smbios_uuid(smbios?)?;
    let digest = digest?;
    if digest.len() != 40 || !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some(AdoptionSourceIdentity {
        smbios_uuid,
        config_digest: digest.to_ascii_lowercase(),
    })
}

fn numbered_slot(key: &str, prefix: &str) -> bool {
    key.strip_prefix(prefix)
        .is_some_and(|index| !index.is_empty() && index.bytes().all(|byte| byte.is_ascii_digit()))
}
