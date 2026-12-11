//! Reserve room, grow an exact backing disk and reconcile the observed size.

use nephos_core::provider::{Outcome, UserError};
use pve_client::{Upid, VolumeOwner};
use serde::{Deserialize, Serialize};
use sqlx::PgConnection;
use time::OffsetDateTime;
use utoipa::ToSchema;

use super::attachment::{self, VolumeRow};
use super::{Error, Result, Storage, VolumeCtx, VolumeStatus, remove_disk, retry_write, wait};

const GIB: u64 = 1 << 30;

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize, ToSchema)]
#[serde(default)]
pub(super) struct State {
    // Keep the realized delta reserved until an inventory sample can include it.
    bytes: u64,
    #[serde(with = "time::serde::rfc3339::option")]
    at: Option<OffsetDateTime>,
    attempt: Option<Attempt>,
}

impl State {
    pub(super) fn is_empty(&self) -> bool {
        self == &Self::default()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize, ToSchema)]
struct Attempt {
    target_gib: u32,
    vmid: u32,
    task: Option<String>,
}

pub(super) async fn reconcile(
    ctx: &VolumeCtx,
    tx: &mut PgConnection,
    row: &VolumeRow,
    status: &mut VolumeStatus,
    owner: &VolumeOwner,
    deleting: bool,
) -> Result<Outcome> {
    if let Some(attempt) = status.growth.attempt.clone() {
        return resume(ctx, tx, row, status, owner, attempt, deleting).await;
    }
    if let Some(outcome) =
        attachment::reconcile(ctx, tx, row, &mut status.attachment, owner, deleting).await?
    {
        return Ok(outcome);
    }
    if deleting {
        return remove_disk(ctx, tx, status, owner).await;
    }
    grow_disk(ctx, tx, row, status, owner).await
}

async fn grow_disk(
    ctx: &VolumeCtx,
    tx: &mut PgConnection,
    row: &VolumeRow,
    status: &mut VolumeStatus,
    owner: &VolumeOwner,
) -> Result<Outcome> {
    let size = match ctx.pve.volume_disk_size(owner).await {
        Ok(size) => size,
        Err(err) => return retry_write(err),
    };
    let target_gib = u32::try_from(row.size_gib).map_err(|_| Error::Reservation)?;
    let target = u64::from(target_gib) * GIB;
    let changed = observe(tx, status, size).await?;
    if size == target {
        return Ok(Outcome::Done);
    }
    if size > target {
        return Ok(refuse("the requested size would shrink the backing disk"));
    }
    let Some(vm_id) = row.vm_id else {
        return Ok(refuse(
            "attach the volume to a Virtual Machine before growing it",
        ));
    };
    if changed {
        return Ok(wait("recorded the latest backing disk size"));
    }
    let Some(vm) = attachment::target(tx, row, vm_id)
        .await?
        .filter(|vm| !vm.deleting)
    else {
        return Ok(wait("waiting for the Virtual Machine to be available"));
    };
    if !has_room(tx, row, status, target_gib, target - size).await? {
        return Ok(refuse(
            "the volume's target storage has insufficient room to grow",
        ));
    }
    status.growth.attempt = Some(Attempt {
        target_gib,
        vmid: u32::try_from(vm.vmid).map_err(|_| Error::Attachment(vm_id))?,
        task: None,
    });
    Ok(wait("reserved room for disk growth"))
}

async fn resume(
    ctx: &VolumeCtx,
    tx: &mut PgConnection,
    row: &VolumeRow,
    status: &mut VolumeStatus,
    owner: &VolumeOwner,
    attempt: Attempt,
    deleting: bool,
) -> Result<Outcome> {
    let node = &status.placement.as_ref().ok_or(Error::Reservation)?.node;
    let completed = if let Some(task) = &attempt.task {
        match ctx.pve.task_status(&Upid::parse(task)?).await {
            Ok(task) if task.status == "stopped" => true,
            _ => return Ok(wait("waiting for the disk resize task")),
        }
    } else {
        // This also covers a request that reached Proxmox before its reply was lost.
        if !matches!(
            ctx.pve.node_has_active_tasks(node, attempt.vmid).await,
            Ok(false)
        ) {
            return Ok(wait(
                "waiting for the Virtual Machine to have no active tasks",
            ));
        }
        false
    };
    let size = match ctx.pve.volume_disk_size(owner).await {
        Ok(size) => size,
        Err(err) => return retry_write(err),
    };
    let target = u64::from(attempt.target_gib) * GIB;
    let changed = observe(tx, status, size).await?;
    if deleting || size >= target || completed {
        status.growth.attempt = None;
        if !deleting && size < target {
            return Ok(refuse(
                "Proxmox stopped the resize without reaching the requested size",
            ));
        }
        return Ok(wait("reconciled the backing disk size"));
    }
    if changed {
        return Ok(wait("recorded the latest backing disk size"));
    }
    let (Some(vm_id), Some(slot)) = (row.vm_id, row.scsi_slot) else {
        status.growth.attempt = None;
        return Ok(refuse("the volume attachment disappeared during growth"));
    };
    let Some(vm) = attachment::target(tx, row, vm_id)
        .await?
        .filter(|vm| !vm.deleting)
    else {
        return Ok(wait("waiting for the Virtual Machine to be available"));
    };
    let slot = u8::try_from(slot).map_err(|_| Error::Attachment(vm_id))?;
    if u32::try_from(vm.vmid).ok() != Some(attempt.vmid) {
        return Err(Error::Attachment(vm_id));
    }
    if !has_room(tx, row, status, attempt.target_gib, target - size).await? {
        status.growth.attempt = None;
        return Ok(refuse(
            "the volume's target storage has insufficient room to grow",
        ));
    }
    match ctx
        .pve
        .resize_volume_disk(owner, attempt.vmid, slot, attempt.target_gib)
        .await
    {
        Ok(task) => {
            status.growth.attempt = Some(Attempt {
                task: Some(task.to_string()),
                ..attempt
            });
            Ok(wait("waiting for the disk resize task"))
        }
        Err(pve_client::Error::Decode(_) | pve_client::Error::InvalidUpid(_)) => {
            Ok(wait("Proxmox did not confirm the disk resize"))
        }
        Err(err) => match retry_write(err) {
            Ok(outcome) => Ok(outcome),
            Err(err) => {
                status.growth.attempt = None;
                Ok(refuse(&err.to_string()))
            }
        },
    }
}

async fn observe(tx: &mut PgConnection, status: &mut VolumeStatus, size: u64) -> Result<bool> {
    let previous = status.observed_size_bytes.replace(size);
    if let Some(previous) = previous.filter(|&previous| previous < size) {
        let sampled_at: Option<OffsetDateTime> =
            sqlx::query_scalar("select observed_at from host_storages where id = $1")
                .bind(
                    status
                        .placement
                        .as_ref()
                        .ok_or(Error::Reservation)?
                        .storage_id,
                )
                .fetch_one(&mut *tx)
                .await?;
        if sampled_at > status.growth.at {
            status.growth.bytes = 0;
        }
        status.growth.bytes += size - previous;
        status.growth.at = Some(
            sqlx::query_scalar("select clock_timestamp()")
                .fetch_one(tx)
                .await?,
        );
    }
    Ok(previous != Some(size))
}

pub(super) async fn has_room(
    tx: &mut PgConnection,
    row: &VolumeRow,
    status: &VolumeStatus,
    target_gib: u32,
    delta: u64,
) -> Result<bool> {
    let placement = status.placement.as_ref().ok_or(Error::Reservation)?;
    // Same host-before-storage lock order as placement.
    let host: Option<uuid::Uuid> = sqlx::query_scalar(
        "select h.id from hosts h join host_storages s on s.host_id = h.id
         where s.id = $1 and h.pve_node = $2 for no key update of h",
    )
    .bind(placement.storage_id)
    .bind(&placement.node)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(host) = host else {
        return Err(Error::Reservation);
    };
    sqlx::query("select id from host_storages where id = $1 for no key update")
        .bind(placement.storage_id)
        .fetch_optional(&mut *tx)
        .await?;
    let storage = sqlx::query_as::<_, Storage>(CAPACITY)
        .bind(row.storage_class_id)
        .bind(i64::try_from(delta).map_err(|_| Error::Reservation)?)
        .bind(placement.storage_id)
        .bind(row.id)
        .bind(i64::from(target_gib))
        .fetch_optional(tx)
        .await?;
    Ok(storage.is_some_and(|s| {
        s.host_id == host && s.node == placement.node && s.name == placement.storage
    }))
}

fn refuse(reason: &str) -> Outcome {
    Outcome::Failed(UserError::new(reason, None))
}

// Check the selected storage and hold outstanding allocations against its sample.
pub(super) const CAPACITY: &str = "
    select s.id, s.host_id, h.pve_node as node, s.pve_storage as name
    from host_storages s join hosts h on h.id = s.host_id
    cross join lateral (
        select coalesce(sum(greatest(ceil(disk.bytes / 1073741824), disk.target_gib))
                        filter (where v.id is distinct from $4::uuid), 0) as logical_gib,
               coalesce(sum(case when s.observed_at is null or created.at is null
                                      or created.at >= s.observed_at then disk.bytes
                                 when (r.status #>> '{growth,at}')::timestamptz >= s.observed_at
                                      then (r.status #>> '{growth,bytes}')::numeric
                                 else 0 end
                      + case when v.id is distinct from $4::uuid
                             then greatest(disk.target_gib * 1073741824 - disk.bytes, 0)
                             else 0 end), 0) as pending_bytes
        from volumes v join resources r on r.id = v.id
        cross join lateral (select (r.status->>'disk_created_at')::timestamptz as at) created
        cross join lateral (
            select coalesce((r.status->>'observed_size_bytes')::numeric,
                            v.size_gib::numeric * 1073741824) as bytes,
                   coalesce((r.status #>> '{growth,attempt,target_gib}')::numeric, 0) as target_gib
        ) disk
        where v.storage_id = s.id
    ) volumes
    where s.storage_class_id = $1 and ($3::uuid is null or s.id = $3)
      and not h.maintenance and s.total_bytes > 0
      and (s.used_bytes::numeric + volumes.pending_bytes + $2::bigint)
          * 100 <= s.total_bytes::numeric * 80
      and (s.disk_limit_gib is null or volumes.logical_gib + $5::bigint +
          (select coalesce(sum(boot_disk_gib), 0) from virtual_machines
           where boot_storage_id = s.id) <= s.disk_limit_gib)
    order by h.id, s.id";
