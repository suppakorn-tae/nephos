//! Backup operations of the VM provider (STO-07, STO-08, UC-13): back up a
//! Nephos Virtual Machine right now, list its backups, and restore a backup
//! as a new Virtual Machine.
//!
//! The API drives these through the [`VmBackups`] trait, so the guarded
//! pve-client calls (ISO-01/02) stay in the provider crate (ARC-01). Every
//! operation waits for the Proxmox task it starts, so an `Ok` answer means
//! Proxmox finished the work:
//!
//! * [`VmBackups::back_up_now`] runs one `vzdump` task for the Virtual
//!   Machine and answers with the backup file Proxmox created.
//! * [`VmBackups::list_backups`] finds the Virtual Machine's backup files on
//!   a storage, without starting anything.
//! * [`VmBackups::restore_backup`] restores a backup file as a **new**
//!   Virtual Machine at a fresh VMID; pve-client refuses a VMID that is
//!   already a Nephos Virtual Machine, so a restore never overwrites.

use std::time::Duration;

use async_trait::async_trait;
use pve_client::{BackupEntry, PveClient, RestoreRequest, VzdumpNowRequest};
use sqlx::PgPool;

use crate::connect_pve;
use crate::error::{Error, Result};

/// How long one call waits for a Proxmox backup or restore task before
/// giving up. The task may still be running afterwards; the caller hears
/// about it (a backup of a large Virtual Machine can outlast the window).
const TASK_WAIT: Duration = Duration::from_secs(120);

/// What the caller asked for when backing up right now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupNowSpec {
    /// Storage to write the backup to.
    pub storage: String,
    /// Backup mode: `snapshot`, `suspend` or `stop`. `None` leaves the
    /// Proxmox default.
    pub mode: Option<String>,
}

/// What the caller asked for when restoring a backup as a new Virtual
/// Machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreBackupSpec {
    /// Storage the backup file is on.
    pub storage: String,
    /// Backup file within that storage, e.g.
    /// `backup/vzdump-qemu-10001-2024_01_01-010000.vma.zst`.
    pub file: String,
    /// I/O bandwidth limit in KiB/s.
    pub bwlimit: Option<u32>,
    /// Target disk format: `raw` or `qcow2`. `None` leaves the Proxmox
    /// default.
    pub format: Option<String>,
}

/// The backup operations of a Nephos Virtual Machine (STO-07, STO-08): the
/// provider crate runs the guarded pve-client calls, so the API never talks
/// to Proxmox itself (ARC-01). Implemented by [`PveBackups`] for the real
/// cluster; tests install a fake.
#[async_trait]
pub trait VmBackups: Send + Sync {
    /// Back up VM `vmid` right now: one Proxmox `vzdump` task, waited until
    /// Proxmox finishes, answered with the backup file Proxmox created (the
    /// Virtual Machine's newest backup on the storage). Every call queues
    /// exactly one task; running the action twice makes two backups.
    async fn back_up_now(&self, vmid: u32, spec: &BackupNowSpec) -> Result<BackupEntry>;

    /// The backups of VM `vmid` that Proxmox holds on `storage`, newest
    /// first. Read-only: nothing is started.
    async fn list_backups(&self, vmid: u32, storage: &str) -> Result<Vec<BackupEntry>>;

    /// Restore backup `spec` of VM `vmid` as a **new** Virtual Machine at
    /// `new_vmid`, and wait until Proxmox finishes. `new_vmid` must be a
    /// fresh VMID from the Nephos range: pve-client refuses a VMID that is
    /// already a Nephos Virtual Machine, so a restore never overwrites an
    /// existing Virtual Machine. The restore runs on the source VM's node.
    async fn restore_backup(
        &self,
        vmid: u32,
        new_vmid: u32,
        spec: &RestoreBackupSpec,
    ) -> Result<()>;
}

/// The Proxmox-backed [`VmBackups`]: every call passes the pve-client guard
/// (ISO-01/02) first, so a non-Nephos Virtual Machine is refused with no
/// mutating request.
#[derive(Clone, Debug)]
pub struct PveBackups {
    pub(crate) pve: PveClient,
}

impl PveBackups {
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

    /// The node VM `vmid` lives on, read through the guard. A Virtual
    /// Machine that left the Nephos pool is [`Error::VmGone`], so no backup
    /// call ever targets a non-Nephos node.
    async fn node_of(&self, vmid: u32) -> Result<String> {
        let vm = self
            .pve
            .find_vm(vmid)
            .await?
            .ok_or(Error::VmGone { vmid })?;
        Ok(vm.node)
    }
}

#[async_trait]
impl VmBackups for PveBackups {
    async fn back_up_now(&self, vmid: u32, spec: &BackupNowSpec) -> Result<BackupEntry> {
        let request = VzdumpNowRequest {
            storage: spec.storage.clone(),
            mode: spec.mode.clone(),
        };
        // Exactly one vzdump task per call; the guard ran inside.
        let upid = self.pve.vzdump_now(vmid, &request).await?;
        self.pve.wait_task(&upid, TASK_WAIT).await?;
        // The backup file Proxmox created: the Virtual Machine's newest
        // backup on the storage. The volume id carries the backup timestamp,
        // so the greatest volume id is the newest.
        let node = self.node_of(vmid).await?;
        self.pve
            .list_backups(&node, &spec.storage)
            .await?
            .into_iter()
            .filter(|entry| entry.vmid == vmid)
            .max_by(|a, b| a.volid.cmp(&b.volid))
            .ok_or(Error::BackupMissing { vmid })
    }

    async fn list_backups(&self, vmid: u32, storage: &str) -> Result<Vec<BackupEntry>> {
        let node = self.node_of(vmid).await?;
        let entries = self.pve.list_backups(&node, storage).await?;
        let mut entries: Vec<BackupEntry> = entries
            .into_iter()
            .filter(|entry| entry.vmid == vmid)
            .collect();
        // Newest first: the volume id carries the backup timestamp.
        entries.sort_by(|a, b| b.volid.cmp(&a.volid));
        Ok(entries)
    }

    async fn restore_backup(
        &self,
        vmid: u32,
        new_vmid: u32,
        spec: &RestoreBackupSpec,
    ) -> Result<()> {
        // The restore runs on the source Virtual Machine's node.
        let node = self.node_of(vmid).await?;
        let request = RestoreRequest {
            storage: spec.storage.clone(),
            file: spec.file.clone(),
            bwlimit: spec.bwlimit,
            format: spec.format.clone(),
            // A fresh VMID never holds a running Virtual Machine.
            ifdown: false,
        };
        let upid = self.pve.restore_backup(&node, new_vmid, &request).await?;
        self.pve.wait_task(&upid, TASK_WAIT).await?;
        Ok(())
    }
}

// Deletes a deleted project's archives for the engine's teardown.
#[path = "backup_reclaim.rs"]
mod backup_reclaim;

#[cfg(test)]
#[path = "backups_tests.rs"]
mod backups_tests;
