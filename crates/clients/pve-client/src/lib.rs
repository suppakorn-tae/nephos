//! Proxmox VE 9 API client with Nephos isolation guards. Hotspot.
//!
//! Only this crate talks to Proxmox (ARC-01), and only providers and the engine
//! call it. The HTTP layer is crate-private, so operations that access a guest
//! go through the guard (ISO-01/02): the VMID must be in range, the guest must be
//! in the Nephos pool and carry the Nephos tag, checked against a fresh read,
//! even when the API token would allow more. VMs and containers share one guard
//! path ([`PveClient::find_vm`] / [`PveClient::find_lxc`]). The read-only
//! [`PveClient::vmid_occupancy`] check uses the VMID range guard and returns only
//! whether the ID is in use across the cluster. [`PveClient::prove_vmid_absent`] adds the
//! per-node guest and task reads that clearing a quarantined VMID needs.
//! [`PveClient::list_adoption_candidates`] reads QEMU members of the configured
//! pool that lack the management tag, regardless of their source VMID.
//! [`PveClient::reclaim_clone`] uses a separate optional recovery token for a
//! reserved clone with a verified source marker and no foreign pool membership.
//!
//! Steps are safe to retry (ARC-03): `start`, `stop`, `shutdown`, `delete`,
//! `clone`, `create_vm`, `create_lxc`, `download_url` and `make_template` return `None`
//! instead of a task when there is nothing left to do. Long operations return a
//! [`Upid`]; store it, then [`PveClient::wait_task`]. One call is *not* in the
//! retry-safe set: [`PveClient::agent_exec`] starts a command in the guest, so
//! a caller that retries must checkpoint the returned agent PID and poll
//! [`PveClient::agent_exec_status`] with it instead of re-submitting.
//! [`PveClient::agent_run`] wraps both (start, then wait) and has the same
//! limit; [`PveClient::agent_wait`] resumes from a stored PID.
//!
//! Besides VMs the client covers storage content and image import (IMG-06,
//! [`PveClient::download_url`]), LXC containers for the VPC gateway (NET-11),
//! the QEMU guest agent (MON-03), console tickets (VM-07/09), RRD statistics
//! (MON-01) and PCI/USB host resource mappings (DEV-01,
//! [`PveClient::pci_mappings`] / [`PveClient::usb_mappings`]).
//!
//! A new VM is created untagged and then tagged ([`PveClient::create_vm`],
//! [`PveClient::finish_untagged_create`]): a pool-scoped token cannot set tags at create.

mod absence;
mod adoption;
mod agent;
mod backup;
mod backup_delete;
mod client;
mod clone;
mod config;
mod console;
mod create;
mod device;
mod error;
mod firewall;
mod guard;
mod lxc;
mod mapping;
mod occupancy;
mod rebuild;
mod sdn;
mod snapshot;
mod storage;
mod task;
mod types;
mod vm_backup_schedule;
mod volume_disk;
mod volume_storage;

pub use absence::VmidAbsence;
pub use adoption::{
    AdoptionCandidate, AdoptionCloneRequest, AdoptionCopyIdentity, AdoptionNetwork,
    AdoptionSourceIdentity, ConfirmedAdoptionSource,
};
pub use agent::{
    AgentExec, AgentExecStatus, AgentFilesystem, AgentInterface, AgentIpAddress, AgentOsInfo,
    AgentOutcome, AgentRunError, AgentRunOptions,
};
pub use backup::{BackupEntry, BackupJob, RestoreRequest, VzdumpNowRequest};
pub use client::{CloneRequest, PveClient, VmConfigUpdate};
pub use config::{Config, Secret, TlsTrust};
pub use console::{ConsoleSocket, ConsoleTicket};
pub use create::VmCreate;
pub use error::{Error, GuardViolation, Result};
pub use firewall::{
    FirewallOptions, IpSet, IpSetEntry, IpSetEntrySpec, LogLevel, OwnershipEvidence, Policy, Rule,
    RuleAction, RuleKind, RuleSpec, SecurityGroup, VmFirewallOptions, VnetFirewallOptions,
};
pub use guard::{DEFAULT_POOL, DEFAULT_TAG, Guard, MIN_VMID_FLOOR};
pub use lxc::{Lxc, LxcCreate, LxcNet, PreparedLxcCreate, PreparedLxcNets, PreparedLxcTask};
pub use mapping::{ResourceKind, ResourceMapping};
pub use occupancy::VmidOccupancy;
pub use rebuild::BootDisk;
pub use sdn::{
    GROUP_PREFIX, IPSET_PREFIX, SDN_ID_MAX, SDN_PREFIX, Subnet, SubnetSpec, SubnetUpdate, VNI_MAX,
    Vnet, VnetSpec, Zone, ZoneSettings, ZoneSpec, ZoneUpdate,
};
pub use snapshot::{CreateSnapshotRequest, Snapshot};
pub use storage::download::{ProjectImage, ProjectImageTransfer};
pub use storage::{Checksum, ChecksumAlgorithm, DownloadUrlRequest, StorageContent, StorageVolume};
pub use task::Upid;
pub use types::{
    ClusterNode, ClusterStatus, NodeInfo, Pool, PoolMember, PowerState, RrdConsolidation, RrdPoint,
    RrdTimeframe, TaskStatus, Version, Vm, VmStatus, VmSummary,
};
pub use volume_storage::VolumeOwner;
