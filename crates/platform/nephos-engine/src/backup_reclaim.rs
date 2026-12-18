//! Project teardown's backup archive reclaim: the engine queues one job per archive, a provider deletes it in Proxmox.

use async_trait::async_trait;
use sqlx::PgPool;
use thiserror::Error;
use uuid::Uuid;

/// The job type of one archive's reclaim job (`backup_reclaim:<backup row id>`).
pub const JOB_TYPE: &str = "backup_reclaim";

/// The backup row a reclaim job's dedupe key names.
pub fn backup_id(dedupe_key: &str) -> Option<Uuid> {
    dedupe_key
        .strip_prefix(JOB_TYPE)?
        .strip_prefix(':')?
        .parse()
        .ok()
}

/// Why an archive could not be deleted.
#[derive(Debug, Error)]
pub enum ArchiveError {
    /// Proxmox is read-only (no quorum): try again when it is back.
    #[error("Proxmox is read-only")]
    ReadOnly,
    /// Proxmox refused or failed; the archive may still exist.
    #[error("{0}")]
    Failed(String),
}

/// Why a reclaim step failed.
#[derive(Debug, Error)]
pub enum ReclaimError {
    /// A database query failed.
    #[error("database: {0}")]
    Sql(#[from] sqlx::Error),
    /// The archive could not be deleted.
    #[error("backup archive: {0}")]
    Archive(#[from] ArchiveError),
}

/// Deletes backup archives in Proxmox. The engine never calls Proxmox itself:
/// the nephos binary installs the VM provider's guarded implementation.
#[async_trait]
pub trait BackupArchives: Send + Sync {
    /// Deletes archive `volid` recorded for VMID `vmid`. Succeeds when the
    /// archive is already gone (ARC-03) and fails when that cannot be told.
    async fn delete_archive(&self, volid: &str, vmid: u32) -> Result<(), ArchiveError>;
}

/// Deletes one backup row's archive and then the row, for a project that is
/// deleting. The row stays until Proxmox confirms the archive is gone, which is
/// what holds the project's teardown back. `false` when there is nothing to do:
/// the row is gone or its project is not deleting.
pub async fn reclaim(
    pool: &PgPool,
    archives: &dyn BackupArchives,
    backup: Uuid,
) -> Result<bool, ReclaimError> {
    let row: Option<(String, i32)> = sqlx::query_as(
        "select b.volid, b.vmid from backups b join projects p on p.id = b.project_id
         where b.id = $1 and p.deleting_at is not null",
    )
    .bind(backup)
    .fetch_optional(pool)
    .await?;
    let Some((volid, vmid)) = row else {
        return Ok(false);
    };
    let vmid = u32::try_from(vmid).map_err(|_| ArchiveError::Failed(format!("VMID {vmid}")))?;
    archives.delete_archive(&volid, vmid).await?;
    sqlx::query("delete from backups where id = $1")
        .bind(backup)
        .execute(pool)
        .await?;
    Ok(true)
}
