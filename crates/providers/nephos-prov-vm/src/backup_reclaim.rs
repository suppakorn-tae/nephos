//! Deletes the backup archives a deleted project left on Proxmox backup storage, for the engine's project teardown.

use std::time::Duration;

use async_trait::async_trait;
use nephos_engine::backup_reclaim::{ArchiveError, BackupArchives};
use pve_client::Error as PveError;

use crate::backups::PveBackups;

/// How long one archive delete waits for its Proxmox task.
const DELETE_WAIT: Duration = Duration::from_secs(120);

#[async_trait]
impl BackupArchives for PveBackups {
    /// Deletes archive `volid` of VMID `vmid` through pve-client's guarded
    /// backup delete, and waits for the Proxmox task. Succeeds when the archive
    /// is already gone, so running it twice gives the same result (ARC-03).
    async fn delete_archive(&self, volid: &str, vmid: u32) -> Result<(), ArchiveError> {
        let storage = volid.split_once(':').map_or(volid, |(storage, _)| storage);
        let task = self
            .pve
            .delete_backup(storage, volid, vmid)
            .await
            .map_err(archive_error)?;
        if let Some(task) = task {
            self.pve
                .wait_task(&task, DELETE_WAIT)
                .await
                .map_err(archive_error)?;
        }
        Ok(())
    }
}

fn archive_error(error: PveError) -> ArchiveError {
    match error {
        PveError::ReadOnly | PveError::QuorumUnavailable(_) => ArchiveError::ReadOnly,
        error => ArchiveError::Failed(error.to_string()),
    }
}

#[cfg(test)]
#[path = "backup_reclaim_tests.rs"]
mod tests;
