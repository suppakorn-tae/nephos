//! Preserve and hand off a VM's attached volumes during guest destruction.

use pve_client::{PveClient, VolumeOwner};
use sqlx::{PgConnection, types::Json};
use uuid::Uuid;

use super::{Error, Result, VolumeStatus, verified_owner};

pub(super) const MISSING_DISK: &str = "Backing disk missing after Virtual Machine deletion";

#[derive(sqlx::FromRow)]
struct Attachment {
    id: Uuid,
    scsi_slot: i16,
    delete_with_vm: bool,
    same_project: bool,
    deleting: bool,
    storage_id: Option<Uuid>,
    status: Json<VolumeStatus>,
}

/// Verified attachments held under the caller's deletion transaction.
pub struct VmDeleteVolumes(Vec<(Attachment, VolumeOwner)>);

impl VmDeleteVolumes {
    /// Lock and verify attachments. The caller must lock the VM row first
    /// and hold the same transaction through detach and finalization.
    pub async fn load(tx: &mut PgConnection, vm_id: Uuid, vmid: u32) -> Result<Self> {
        let rows: Vec<Attachment> = sqlx::query_as(
            "select v.id, coalesce(v.scsi_slot,
                           (r.status #>> '{attachment,pending,scsi_slot}')::smallint) as scsi_slot,
                    v.delete_with_vm, v.storage_id, r.status,
                    r.project_id = vm.project_id as same_project,
                    r.deleting_at is not null as deleting
             from volumes v join resources r on r.id = v.id
             join resources vm on vm.id = $1
             where v.vm_id = $1 or (v.vm_id is null
                 and r.status #>> '{attachment,pending,vm_id}' = $1::uuid::text)
             order by v.id for no key update of r, v",
        )
        .bind(vm_id)
        .fetch_all(&mut *tx)
        .await?;
        let mut volumes = Vec::with_capacity(rows.len());
        for row in rows {
            // The disk delete committed, but the engine still owns removal
            // of the resource row and its attachment.
            if row.same_project
                && row.deleting
                && row.storage_id.is_none()
                && row.status.0 == VolumeStatus::default()
            {
                return Err(Error::AttachmentDeletePending(row.id));
            }
            let place = row
                .status
                .placement
                .as_ref()
                .filter(|place| {
                    row.same_project
                        && row.status.disk_created_at.is_some()
                        && row.storage_id == Some(place.storage_id)
                        && u32::try_from(place.owner_vmid).ok() != Some(vmid)
                })
                .ok_or(Error::Attachment(row.id))?;
            let owner = verified_owner(tx, place).await?;
            volumes.push((row, owner));
        }
        Ok(Self(volumes))
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Detach every disk, including disks selected for later deletion.
    pub async fn detach(&self, pve: &PveClient, vmid: u32) -> Result<()> {
        for (volume, owner) in &self.0 {
            let slot = u8::try_from(volume.scsi_slot).map_err(|_| Error::Attachment(volume.id))?;
            pve.detach_volume_disk_for_vm_delete(owner, vmid, slot)
                .await?;
        }
        Ok(())
    }

    /// Check storage after destruction, clear the attachment and queue any
    /// selected disk for normal volume deletion in the caller's transaction.
    pub async fn finish(self, tx: &mut PgConnection, pve: &PveClient) -> Result<()> {
        for (volume, owner) in self.0 {
            let exists = pve.volume_disk_exists(&owner).await?;
            sqlx::query("update volumes set vm_id = null, scsi_slot = null where id = $1")
                .bind(volume.id)
                .execute(&mut *tx)
                .await?;
            sqlx::query("update resources set status = status - 'attachment' where id = $1")
                .bind(volume.id)
                .execute(&mut *tx)
                .await?;
            if !exists {
                let disk = owner.volume_id();
                let reason = format!("{MISSING_DISK}: {disk}");
                sqlx::query(
                    "update resources set phase = 'error', error_reason = $2, error_hint = null,
                            updated_at = now() where id = $1",
                )
                .bind(volume.id)
                .bind(&reason)
                .execute(&mut *tx)
                .await?;
                tracing::error!(volume_id = %volume.id, %disk, "{MISSING_DISK}");
            } else if volume.delete_with_vm {
                nephos_engine::reconcile::request_delete(tx, volume.id, None).await?;
            }
        }
        Ok(())
    }
}
