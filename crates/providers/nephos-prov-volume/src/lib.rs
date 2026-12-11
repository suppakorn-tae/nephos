//! Reconcile independent block disks using durable placement and VMID reservations.

use std::time::Duration;

use async_trait::async_trait;
use attachment::VolumeRow;
use nephos_core::operation::StepOutcome;
use nephos_core::provider::{Outcome, Provider, Step, UserError, ValidationFailure};
use nephos_core::resource::{Phase, Resource};
use nephos_ipam::{VmidPurpose, allocate_vmid_in, release_vmid_in};
use pve_client::{PveClient, Upid, VolumeOwner};
use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, PgPool, types::Json};
use time::OffsetDateTime;
use utoipa::ToSchema;
use uuid::Uuid;

mod attachment;
mod vm_delete;
pub use vm_delete::VmDeleteVolumes;

#[cfg(test)]
mod tests;

/// Desired block volume settings. The spec store resolves a missing class at intake.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize, ToSchema)]
pub struct VolumeSpec {
    pub size_gib: u32,
    pub storage_class_id: Option<Uuid>,
    pub vm_id: Option<Uuid>,
}

/// Durable lifecycle state. Placement exists before the first Proxmox write.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize, ToSchema)]
#[serde(default)]
pub struct VolumeStatus {
    pub placement: Option<VolumePlacement>,
    #[serde(with = "time::serde::rfc3339::option", default)]
    pub disk_created_at: Option<OffsetDateTime>,
    pub delete_task: Option<String>,
    #[serde(skip_serializing_if = "attachment::State::is_empty")]
    attachment: attachment::State,
}

/// The exact backing disk and the reservation that authorizes operations on it.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize, ToSchema)]
pub struct VolumePlacement {
    pub storage_id: Uuid,
    pub node: String,
    pub storage: String,
    pub owner_vmid: i32,
    pub volume_id: String,
}

/// Block volume provider for the engine's typed provider adapter.
#[derive(Clone, Copy, Debug, Default)]
pub struct VolumeProvider;

/// Services used by the volume provider.
#[derive(Clone, Debug)]
pub struct VolumeCtx {
    pub pool: PgPool,
    pub pve: PveClient,
}

type Volume = Resource<VolumeSpec, VolumeStatus>;
type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Db(#[from] sqlx::Error),
    #[error(transparent)]
    Ipam(#[from] nephos_ipam::Error),
    #[error(transparent)]
    Pve(#[from] pve_client::Error),
    #[error("volume placement or owner reservation does not match the stored disk")]
    Reservation,
    #[error("no eligible local storage has enough space in this class")]
    Capacity,
    #[error("cannot verify the attachment of data volume {0}")]
    Attachment(Uuid),
    #[error("cannot verify same-host project placement for Virtual Machine {0}")]
    AttachmentTarget(Uuid),
    #[error("the Virtual Machine has no free data disk slot")]
    NoDataSlot,
    #[error("waiting for deletion of data volume {0} to finish")]
    AttachmentDeletePending(Uuid),
    #[error("{0}")]
    MissingAfterVmDelete(String),
}

#[async_trait]
impl Provider for VolumeProvider {
    const KIND: &'static str = "volume";
    type Spec = VolumeSpec;
    type Status = VolumeStatus;
    type Ctx = VolumeCtx;

    async fn validate(
        &self,
        _ctx: &VolumeCtx,
        new: &VolumeSpec,
        old: Option<&VolumeSpec>,
    ) -> std::result::Result<(), ValidationFailure> {
        if new.size_gib == 0 || new.size_gib > i32::MAX as u32 {
            return Err(ValidationFailure::new("volume size is out of range", None));
        }
        if old.is_none() && new.vm_id.is_some() {
            return Err(ValidationFailure::new(
                "create the volume before attaching it",
                None,
            ));
        }
        if old.is_some_and(|old| {
            old.size_gib != new.size_gib || old.storage_class_id != new.storage_class_id
        }) {
            return Err(ValidationFailure::new(
                "volume size and storage class cannot be changed",
                None,
            ));
        }
        Ok(())
    }

    async fn reconcile(&self, ctx: &VolumeCtx, r: &mut Volume) -> Outcome {
        run(ctx, r, false).await.unwrap_or_else(failed)
    }

    async fn delete(&self, ctx: &VolumeCtx, r: &mut Volume) -> Outcome {
        run(ctx, r, true).await.unwrap_or_else(failed)
    }
}

fn failed(error: Error) -> Outcome {
    Outcome::Failed(UserError::new(error.to_string(), None))
}

fn wait(reason: &str) -> Outcome {
    Outcome::Wait(reason.into(), Duration::from_secs(5))
}

fn progress(seq: u32, name: &'static str) -> Outcome {
    Outcome::Progress(Step {
        seq,
        name,
        outcome: StepOutcome::Ok,
    })
}

/// Reload the locked lifecycle state before making any Proxmox writes.
async fn run(ctx: &VolumeCtx, r: &mut Volume, deleting: bool) -> Result<Outcome> {
    let id = r.id.as_uuid();
    let mut tx = ctx.pool.begin().await?;
    let Some(row) = VolumeRow::lock(&mut tx, id).await? else {
        if deleting {
            r.status = VolumeStatus::default();
            return Ok(Outcome::Done);
        }
        return Err(sqlx::Error::RowNotFound.into());
    };

    let mut status = row.status.0.clone();
    r.status = row.status.0.clone();
    if !deleting && row.deleting {
        return Ok(wait("volume deletion was requested"));
    }
    if !deleting
        && let Some(reason) = row
            .error_reason
            .as_ref()
            .filter(|r| r.starts_with(vm_delete::MISSING_DISK))
    {
        return Err(Error::MissingAfterVmDelete(reason.clone()));
    }
    if status.placement.as_ref().map(|p| p.storage_id) != row.storage_id {
        return Err(Error::Reservation);
    }
    let outcome = if let Some(placement) = &status.placement {
        let owner = verified_owner(&mut tx, placement).await?;
        if !deleting && status.disk_created_at.is_none() {
            match ctx
                .pve
                .create_volume_disk(&owner, row.size_gib as u32)
                .await
            {
                Ok(volid) if volid == placement.volume_id => {
                    status.disk_created_at = Some(
                        sqlx::query_scalar("select clock_timestamp()")
                            .fetch_one(&mut *tx)
                            .await?,
                    );
                    progress(1, "create disk")
                }
                Ok(_) => return Err(Error::Reservation),
                Err(err) => retry_write(err)?,
            }
        } else if let Some(outcome) =
            attachment::reconcile(ctx, &mut tx, &row, &mut status.attachment, &owner, deleting)
                .await?
        {
            outcome
        } else if deleting {
            remove_disk(ctx, &mut tx, &mut status, &owner).await?
        } else {
            r.phase = Phase::Ready;
            r.mark_observed();
            Outcome::Done
        }
    } else if row.vm_id.is_some() || !status.attachment.is_empty() {
        return Err(Error::Attachment(id));
    } else if deleting {
        Outcome::Done
    } else {
        status.placement = Some(reserve(ctx, &mut tx, &row).await?);
        progress(0, "place volume")
    };

    if status != r.status {
        sqlx::query("update volumes set storage_id = $2 where id = $1")
            .bind(id)
            .bind(status.placement.as_ref().map(|p| p.storage_id))
            .execute(&mut *tx)
            .await?;
        sqlx::query("update resources set status = $2 where id = $1")
            .bind(id)
            .bind(Json(&status))
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    r.status = status;
    if !deleting && matches!(r.phase, Phase::Pending | Phase::Updating) {
        r.phase = Phase::Provisioning;
    }
    Ok(outcome)
}

async fn verified_owner(tx: &mut PgConnection, place: &VolumePlacement) -> Result<VolumeOwner> {
    let purpose: Option<String> =
        sqlx::query_scalar("select purpose::text from vmids where vmid = $1 for update")
            .bind(place.owner_vmid)
            .fetch_optional(tx)
            .await?;
    let owner = VolumeOwner::from_verified_reservation(
        u32::try_from(place.owner_vmid).map_err(|_| Error::Reservation)?,
        purpose.as_deref().ok_or(Error::Reservation)?,
        &place.node,
        &place.storage,
    )?;
    if owner.volume_id() != place.volume_id {
        return Err(Error::Reservation);
    }
    Ok(owner)
}

async fn remove_disk(
    ctx: &VolumeCtx,
    tx: &mut PgConnection,
    status: &mut VolumeStatus,
    owner: &VolumeOwner,
) -> Result<Outcome> {
    if let Some(task) = &status.delete_task {
        let task = Upid::parse(task)?;
        match ctx.pve.task_status(&task).await {
            Ok(task) if task.status == "stopped" => {}
            _ => return Ok(wait("waiting for the storage deletion task")),
        }
    }
    // A retry can lack the UPID if the delete response never arrived.
    if !matches!(ctx.pve.volume_has_active_tasks(owner).await, Ok(false)) {
        return Ok(wait("waiting for the volume owner to have no active tasks"));
    }
    match ctx.pve.free_volume_disk(owner).await {
        Ok(Some(task)) => {
            status.delete_task = Some(task.to_string());
            Ok(wait("waiting for the storage deletion task"))
        }
        Ok(None) => {
            // Check again after observing absence, as required for release.
            if !matches!(ctx.pve.volume_has_active_tasks(owner).await, Ok(false)) {
                return Ok(wait("could not confirm absence of active volume tasks"));
            }
            let placement = status.placement.as_ref().ok_or(Error::Reservation)?;
            release_vmid_in(tx, placement.owner_vmid).await?;
            *status = VolumeStatus::default();
            Ok(Outcome::Done)
        }
        Err(err) => retry_write(err),
    }
}

fn retry_write(err: pve_client::Error) -> Result<Outcome> {
    match err {
        pve_client::Error::Transport(_)
        | pve_client::Error::Api {
            status: 500..=599, ..
        } => Ok(wait("Proxmox did not confirm the disk operation")),
        other => Err(other.into()),
    }
}

#[derive(sqlx::FromRow)]
struct Storage {
    id: Uuid,
    host_id: Uuid,
    node: String,
    name: String,
}

// Count volume reservations until an inventory sample can include the disk.
const CAPACITY: &str = "
    select s.id, s.host_id, h.pve_node as node, s.pve_storage as name
    from host_storages s join hosts h on h.id = s.host_id
    cross join lateral (
        select coalesce(sum(v.size_gib), 0) as logical_gib,
               coalesce(sum(v.size_gib) filter (
                   where s.observed_at is null
                      or (r.status->>'disk_created_at')::timestamptz >= s.observed_at
                      or r.status->>'disk_created_at' is null
               ), 0) as pending_gib
        from volumes v join resources r on r.id = v.id
        where v.storage_id = s.id
    ) volumes
    where s.storage_class_id = $1 and ($3::uuid is null or s.id = $3)
      and not h.maintenance and s.total_bytes > 0
      and (s.used_bytes::numeric + (volumes.pending_gib::numeric + $2::integer) * 1073741824)
          * 100 <= s.total_bytes::numeric * 80
      and (s.disk_limit_gib is null or volumes.logical_gib::numeric + $2 +
          (select coalesce(sum(boot_disk_gib), 0) from virtual_machines
           where boot_storage_id = s.id) <= s.disk_limit_gib)
    order by h.id, s.id";

async fn reserve(
    ctx: &VolumeCtx,
    tx: &mut PgConnection,
    row: &VolumeRow,
) -> Result<VolumePlacement> {
    let candidates = sqlx::query_as::<_, Storage>(CAPACITY)
        .bind(row.storage_class_id)
        .bind(row.size_gib)
        .bind(None::<Uuid>)
        .fetch_all(&mut *tx)
        .await?;
    for entry in candidates {
        if !ctx
            .pve
            .supports_volume_storage(&entry.node, &entry.name)
            .await?
        {
            continue;
        }
        // Same host-before-storage lock order as VM placement. Re-read after
        // acquiring both locks so a concurrent volume reservation is visible.
        sqlx::query("select id from hosts where id = $1 for no key update")
            .bind(entry.host_id)
            .fetch_optional(&mut *tx)
            .await?;
        sqlx::query("select id from host_storages where id = $1 for no key update")
            .bind(entry.id)
            .fetch_optional(&mut *tx)
            .await?;
        let current = sqlx::query_as::<_, Storage>(CAPACITY)
            .bind(row.storage_class_id)
            .bind(row.size_gib)
            .bind(entry.id)
            .fetch_optional(&mut *tx)
            .await?;
        let Some(current) = current
            .filter(|c| c.host_id == entry.host_id && c.node == entry.node && c.name == entry.name)
        else {
            continue;
        };
        let min = i32::try_from(ctx.pve.guard().min_vmid()).map_err(|_| Error::Reservation)?;
        let vmid = allocate_vmid_in(tx, VmidPurpose::Volume, min).await?;
        let owner = VolumeOwner::from_verified_reservation(
            u32::try_from(vmid).map_err(|_| Error::Reservation)?,
            "volume",
            &current.node,
            &current.name,
        )?;
        return Ok(VolumePlacement {
            storage_id: current.id,
            node: current.node,
            storage: current.name,
            owner_vmid: vmid,
            volume_id: owner.volume_id(),
        });
    }
    Err(Error::Capacity)
}
