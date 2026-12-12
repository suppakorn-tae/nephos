//! Snapshot operations of the VM provider (STO-05, UC-13): create, delete
//! and roll back snapshots of a Nephos Virtual Machine. One Proxmox QEMU
//! snapshot covers the Virtual Machine and its attached volumes together.
//!
//! The API drives these through the [`VmSnapshots`] trait, so the guarded
//! pve-client calls (ISO-01/02) stay in the provider crate (ARC-01). Every
//! operation waits for the Proxmox task it starts, so an `Ok` answer means
//! Proxmox finished the work:
//!
//! * [`VmSnapshots::create_snapshot`] takes a snapshot, with or without the
//!   Virtual Machine's memory state (RAM).
//! * [`VmSnapshots::delete_snapshot`] removes one; an already-gone snapshot
//!   is `Ok(false)`, so retrying is safe (ARC-03).
//! * [`VmSnapshots::rollback_snapshot`] restores one; a running Virtual
//!   Machine is stopped first — graceful shutdown, then a hard stop — and
//!   the outcome says so.

use std::time::Duration;

use async_trait::async_trait;
use pve_client::{CreateSnapshotRequest, PowerState, PveClient};
use sqlx::PgPool;

use crate::connect_pve;
use crate::error::{Error, Result};

/// How long one call waits for a Proxmox snapshot task before giving up.
/// The task may still be running afterwards; the caller hears about it.
const TASK_WAIT: Duration = Duration::from_secs(60);
/// How long the graceful shutdown may take before the hard stop fallback
/// (the same window as the VM lifecycle stop).
const GRACEFUL_WAIT: Duration = Duration::from_secs(25);
/// Proxmox ends a guest shutdown task itself after this many seconds.
const SHUTDOWN_TIMEOUT_SECS: u32 = 20;

/// What the caller asked for when taking a snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotSpec {
    /// The snapshot name (Proxmox rules: a letter first, then letters,
    /// digits, `-` or `_`, at most 40 characters).
    pub name: String,
    /// Include the Virtual Machine's memory state (RAM); `None` leaves the
    /// Proxmox default (disk only).
    pub vmstate: Option<bool>,
    /// A human-readable description.
    pub description: Option<String>,
}

/// What a roll back did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RollbackOutcome {
    /// `true` when the Virtual Machine was running and had to be stopped
    /// before the roll back.
    pub stopped_first: bool,
}

/// The snapshot operations of a Nephos Virtual Machine (STO-05): the
/// provider crate runs the guarded pve-client calls, so the API never talks
/// to Proxmox itself (ARC-01). Implemented by [`PveSnapshots`] for the real
/// cluster; tests install a fake.
#[async_trait]
pub trait VmSnapshots: Send + Sync {
    /// Take a snapshot of VM `vmid`, with or without its memory state, and
    /// wait until Proxmox finishes. Idempotent by name: a second call with
    /// the same name is refused by Proxmox, never taken twice.
    async fn create_snapshot(&self, vmid: u32, spec: &SnapshotSpec) -> Result<()>;

    /// Delete snapshot `name` of VM `vmid` and wait until Proxmox finishes.
    /// `Ok(false)` when the snapshot is already gone, so retrying is safe.
    async fn delete_snapshot(&self, vmid: u32, name: &str) -> Result<bool>;

    /// Roll VM `vmid` back to snapshot `name` and wait until Proxmox
    /// finishes. A running VM is stopped first; the outcome says so.
    async fn rollback_snapshot(&self, vmid: u32, name: &str) -> Result<RollbackOutcome>;
}

/// The Proxmox-backed [`VmSnapshots`]: every call passes the pve-client
/// guard (ISO-01/02) first, so a non-Nephos VM is refused with no request.
#[derive(Clone, Debug)]
pub struct PveSnapshots {
    pve: PveClient,
}

impl PveSnapshots {
    /// A service over an existing Proxmox client (wiring, tests).
    #[must_use]
    pub fn from_client(pve: PveClient) -> Self {
        Self { pve }
    }

    /// A service over the stored Proxmox connection (DB-09).
    pub async fn connect(
        pool: &PgPool,
        secrets: &nephos_store::secrets::SecretStore,
    ) -> Result<Self> {
        Ok(Self {
            pve: connect_pve(pool, secrets).await?,
        })
    }

    /// Waits for a Proxmox task; on timeout the task keeps running and the
    /// caller hears `Error::TaskTimeout`.
    async fn wait(&self, upid: &pve_client::Upid) -> Result<()> {
        self.pve.wait_task(upid, TASK_WAIT).await?;
        Ok(())
    }

    /// Stops VM `vmid` when it is running: a graceful ACPI shutdown first,
    /// then a hard stop that overrules a guest which did not answer. Returns
    /// whether the VM was running (and is now stopped). A VM that is still
    /// running afterwards is never rolled back: [`Error::VmNotStopped`].
    async fn stop_if_running(&self, vmid: u32) -> Result<bool> {
        let status = self.pve.vm_status(vmid).await?;
        if status.power() != PowerState::Running {
            return Ok(false);
        }
        if let Some(upid) = self.pve.shutdown_vm(vmid, SHUTDOWN_TIMEOUT_SECS).await? {
            match self.pve.wait_task(&upid, GRACEFUL_WAIT).await {
                Ok(()) => return Ok(true),
                // The guest ignored the shutdown (or it failed): fall back
                // to the hard stop. Anything else is a real error.
                Err(
                    pve_client::Error::TaskTimeout { .. } | pve_client::Error::TaskFailed { .. },
                ) => {}
                Err(error) => return Err(error.into()),
            }
        }
        if let Some(upid) = self.pve.stop_vm(vmid).await? {
            self.wait(&upid).await?;
        }
        let status = self.pve.vm_status(vmid).await?;
        if status.power() == PowerState::Running {
            return Err(Error::VmNotStopped { vmid });
        }
        Ok(true)
    }
}

#[async_trait]
impl VmSnapshots for PveSnapshots {
    async fn create_snapshot(&self, vmid: u32, spec: &SnapshotSpec) -> Result<()> {
        let request = CreateSnapshotRequest {
            snapname: spec.name.clone(),
            vmstate: spec.vmstate,
            description: spec.description.clone(),
        };
        let upid = self.pve.create_snapshot(vmid, &request).await?;
        self.wait(&upid).await
    }

    async fn delete_snapshot(&self, vmid: u32, name: &str) -> Result<bool> {
        let Some(upid) = self.pve.delete_snapshot(vmid, name).await? else {
            // Proxmox answered 404: already gone, a clean no-op (ARC-03).
            return Ok(false);
        };
        self.wait(&upid).await?;
        Ok(true)
    }

    async fn rollback_snapshot(&self, vmid: u32, name: &str) -> Result<RollbackOutcome> {
        let stopped_first = self.stop_if_running(vmid).await?;
        let upid = self.pve.rollback_snapshot(vmid, name).await?;
        self.wait(&upid).await?;
        Ok(RollbackOutcome { stopped_first })
    }
}

#[cfg(test)]
#[path = "snapshots_tests.rs"]
mod snapshots_tests;
