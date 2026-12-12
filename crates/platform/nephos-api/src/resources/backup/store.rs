//! The database helpers of the backup routes: the `backups` row is Nephos's
//! record of a backup file (STO-07). A back up now records its row after the
//! Proxmox task finished, so a failed action leaves no half state; the unique
//! `volid` makes a duplicate record a clean no-op.

use time::OffsetDateTime;
use uuid::Uuid;

use nephos_ipam::{DEFAULT_VMID_MIN, VmidPurpose};
use pve_client::BackupEntry;
use sqlx::PgPool;

use super::errors::{BackupError, vmid_error};

/// One `backups` row, enough to read or act on a backup.
#[derive(sqlx::FromRow)]
pub(super) struct BackupRow {
    pub id: Uuid,
    pub vm_id: Uuid,
    pub vmid: i32,
    pub volid: String,
    pub size_bytes: Option<i64>,
    pub started_at: OffsetDateTime,
    pub finished_at: Option<OffsetDateTime>,
}

impl BackupRow {
    pub(super) fn into_view(self) -> super::BackupView {
        super::BackupView {
            id: Some(self.id),
            vm: self.vm_id,
            vmid: self.vmid.max(0) as u32,
            volid: self.volid,
            size_bytes: self.size_bytes,
            started_at: Some(self.started_at),
            finished_at: self.finished_at,
            stored: true,
        }
    }
}

/// The VMID of a Virtual Machine of this project; anything else (unknown,
/// another project's, being deleted) is the same `404` (ACC-01).
pub(super) async fn vm_vmid(pool: &PgPool, project: Uuid, vm: Uuid) -> Result<u32, BackupError> {
    let vmid: i32 = sqlx::query_scalar(
        "select v.vmid from virtual_machines v join resources r on r.id = v.id \
         where v.id = $1 and r.project_id = $2 and r.deleting_at is null",
    )
    .bind(vm)
    .bind(project)
    .fetch_optional(pool)
    .await?
    .ok_or(BackupError::Gone)?;
    u32::try_from(vmid).map_err(|_| BackupError::Gone)
}

/// The stored `backups` rows of one Virtual Machine, oldest first.
pub(super) async fn stored_backups(pool: &PgPool, vm: Uuid) -> Result<Vec<BackupRow>, BackupError> {
    sqlx::query_as::<_, BackupRow>(
        "select id, vm_id, vmid, volid, size_bytes, started_at, finished_at \
         from backups where vm_id = $1 order by started_at, volid",
    )
    .bind(vm)
    .fetch_all(pool)
    .await
    .map_err(BackupError::Sql)
}

/// Records the backup file Proxmox created for a back up now. The unique
/// `volid` turns a duplicate record into a no-op: the existing row comes
/// back, so running the route twice over one file is safe (ARC-03).
#[allow(clippy::too_many_arguments)]
pub(super) async fn insert_backup_row(
    pool: &PgPool,
    vm: Uuid,
    project: Uuid,
    vmid: u32,
    entry: &BackupEntry,
    started_at: OffsetDateTime,
    finished_at: OffsetDateTime,
) -> Result<BackupRow, BackupError> {
    let size = entry.size.and_then(|size| i64::try_from(size).ok());
    let inserted = sqlx::query(
        "insert into backups (vm_id, project_id, vmid, volid, size_bytes, started_at, \
         finished_at) \
         values ($1, $2, $3, $4, $5, $6, $7) on conflict (volid) do nothing",
    )
    .bind(vm)
    .bind(project)
    .bind(i64::from(vmid))
    .bind(&entry.volid)
    .bind(size)
    .bind(started_at)
    .bind(finished_at)
    .execute(pool)
    .await?;
    if inserted.rows_affected() == 0 {
        // A row for this file already exists: return it, never duplicate.
        return stored_backup_by_volid(pool, &entry.volid).await;
    }
    sqlx::query_as::<_, BackupRow>(
        "select id, vm_id, vmid, volid, size_bytes, started_at, finished_at \
         from backups where volid = $1",
    )
    .bind(&entry.volid)
    .fetch_one(pool)
    .await
    .map_err(BackupError::Sql)
}

/// The stored row of one backup file.
async fn stored_backup_by_volid(pool: &PgPool, volid: &str) -> Result<BackupRow, BackupError> {
    sqlx::query_as::<_, BackupRow>(
        "select id, vm_id, vmid, volid, size_bytes, started_at, finished_at \
         from backups where volid = $1",
    )
    .bind(volid)
    .fetch_one(pool)
    .await
    .map_err(BackupError::Sql)
}

/// A fresh VMID from the Nephos range for the restore (ARC-03): the lowest
/// free number at or above the install's floor. The number stays in `vmids`
/// until a Virtual Machine row references it or the reaper takes it back.
pub(super) async fn allocate_restore_vmid(pool: &PgPool) -> Result<u32, BackupError> {
    let vmid_min: Option<i32> =
        sqlx::query_scalar("select vmid_min from proxmox_connections order by id limit 1")
            .fetch_optional(pool)
            .await?;
    let floor = vmid_min.unwrap_or(DEFAULT_VMID_MIN).max(DEFAULT_VMID_MIN);
    let vmid = nephos_ipam::allocate_vmid(pool, VmidPurpose::Vm, floor)
        .await
        .map_err(vmid_error)?;
    u32::try_from(vmid).map_err(|_| BackupError::Conflict("no Virtual Machine id is free"))
}
