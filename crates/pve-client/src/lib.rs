//! Proxmox VE 9 API client. Enforces the isolation guards (tag, pool, VMID >= 10000) on every call. Hotspot.
//!
//! Only this crate talks to Proxmox (ARC-01), and only providers and the engine
//! call it. The HTTP layer is private, so every VM call goes through the guard
//! (ISO-01/02): the VMID must be in range, the VM must be in the Nephos pool and
//! carry the Nephos tag, checked against a fresh read, even when the API token
//! would allow more.
//!
//! Steps are safe to retry (ARC-03): `start`, `stop`, `shutdown`, `delete` and
//! `clone` return `None` instead of a task when there is nothing left to do.
//! Long operations return a [`Upid`]; store it, then [`PveClient::wait_task`].

mod client;
mod config;
mod error;
mod firewall;
mod guard;
mod sdn;
mod task;
mod types;

pub use client::{CloneRequest, PveClient, VmConfigUpdate};
pub use config::{Config, Secret, TlsTrust};
pub use error::{Error, GuardViolation, Result};
pub use firewall::{
    FirewallOptions, IpSet, IpSetEntry, IpSetEntrySpec, LogLevel, Policy, Rule, RuleAction,
    RuleKind, RuleSpec, SecurityGroup, VmFirewallOptions, VnetFirewallOptions,
};
pub use guard::{DEFAULT_POOL, DEFAULT_TAG, Guard, MIN_VMID_FLOOR};
pub use sdn::{
    GROUP_PREFIX, IPSET_PREFIX, SDN_ID_MAX, SDN_PREFIX, Subnet, SubnetSpec, VNI_MAX, Vnet,
    VnetSpec, Zone, ZoneSpec,
};
pub use task::Upid;
pub use types::{
    ClusterNode, ClusterStatus, NodeInfo, Pool, PoolMember, PowerState, TaskStatus, Version, Vm,
    VmStatus, VmSummary,
};
