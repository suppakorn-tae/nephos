//! Delete a VM while preserving independently owned data disks.

use super::*;
use crate::provider::restore::RestoreAttempt;

#[derive(sqlx::FromRow)]
struct DeleteVm {
    vmid: i32,
    checkpoint: Option<String>,
    placed_node: Option<String>,
    restored: bool,
    manages_backup: bool,
}

impl VmProvider {
    pub(crate) async fn delete_outcome(&self, ctx: &VmCtx, id: uuid::Uuid) -> Outcome {
        match self.delete_inner(ctx, id).await {
            Ok(()) => Outcome::Done,
            Err(Error::Volume(error @ nephos_prov_volume::Error::AttachmentDeletePending(_))) => {
                Outcome::Wait(WaitReason::new(error.to_string()), Duration::from_secs(5))
            }
            Err(Error::Pve(pve_client::Error::TaskTimeout { .. })) => Outcome::Wait(
                WaitReason::new("waiting for the Proxmox task"),
                TASK_WAIT_AFTER,
            ),
            Err(error @ Error::ActiveDeleteTask(_)) => {
                Outcome::Wait(WaitReason::new(error.to_string()), TASK_WAIT_AFTER)
            }
            Err(e) => {
                if crate::provider::transient(&e) {
                    return Outcome::Wait(
                        WaitReason::new("Proxmox is unreachable; retrying"),
                        Duration::from_secs(30),
                    );
                }
                let (reason, hint) = crate::provider::user_message(&e);
                Outcome::Failed(nephos_core::provider::UserError::new(reason, hint))
            }
        }
    }

    /// Remove the guest, then commit volume state and VM allocation cleanup
    /// together. A retry rechecks the guest and the backing disks.
    pub(crate) async fn delete_inner(&self, ctx: &VmCtx, id: uuid::Uuid) -> Result<()> {
        loop {
            let mut tx = ctx.pool.begin().await?;
            // Serialize submissions and prevent new attachment references
            // while the volume provider verifies and detaches the current set.
            let vm = sqlx::query_as::<_, DeleteVm>(
                "select v.vmid, v.pve_task_upid as checkpoint, h.pve_node as placed_node,
                        v.restore_snapshot_id is not null as restored,
                        v.backup_schedule_managed as manages_backup
                 from virtual_machines v left join hosts h on h.id = v.host_id
                 where v.id = $1 for update of v",
            )
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
            let Some(DeleteVm {
                vmid,
                checkpoint,
                placed_node,
                restored,
                manages_backup,
            }) = vm
            else {
                return Ok(());
            };
            let guest_vmid = u32::try_from(vmid).map_err(|_| Error::BadRowValue {
                column: "vmid",
                value: vmid.to_string(),
            })?;

            let attempt = if restored {
                RestoreAttempt::load(&mut *tx, id).await?
            } else {
                None
            };
            if let Some(upid) = checkpoint.as_deref()
                && restored
                && matches!(task_kind(upid), Some("qmclone" | "imgdel"))
            {
                match ctx.pve.wait_task(&Upid::parse(upid)?, TASK_WAIT).await {
                    Ok(()) => {}
                    Err(pve_client::Error::TaskFailed { .. })
                        if task_kind(upid) == Some("qmclone") => {}
                    Err(error @ pve_client::Error::TaskFailed { .. }) => {
                        row::set_task_upid(&mut *tx, id, None).await?;
                        tx.commit().await?;
                        return Err(error.into());
                    }
                    Err(error) => return Err(error.into()),
                }
            }
            let has_checkpoint = checkpoint.is_some();
            if manages_backup {
                ctx.pve.remove_vm_backup_schedule(id, guest_vmid).await?;
            }
            let volumes = if let Some(checkpoint) =
                checkpoint.filter(|upid| task_kind(upid) == Some("qmdestroy"))
            {
                let upid = Upid::parse(&checkpoint)?;
                match ctx.pve.wait_task(&upid, TASK_WAIT).await {
                    Ok(()) => {}
                    Err(error @ pve_client::Error::TaskFailed { .. }) => {
                        row::set_task_upid(&mut *tx, id, None).await?;
                        tx.commit().await?;
                        return Err(error.into());
                    }
                    Err(error) => return Err(error.into()),
                }
                nephos_prov_volume::VmDeleteVolumes::load(&mut tx, id, guest_vmid).await?
            } else {
                let guest = if restored {
                    ctx.pve.find_snapshot_clone(guest_vmid, id).await?
                } else {
                    ctx.pve.find_vm(guest_vmid).await?
                };
                if guest.is_none()
                    && !has_checkpoint
                    && let Some(attempt) = &attempt
                {
                    if let Some(upid) = attempt.recover(ctx, guest_vmid).await? {
                        row::set_task_upid(&mut *tx, id, Some(upid.as_str())).await?;
                        tx.commit().await?;
                        continue;
                    }
                    if attempt
                        .may_still_be_running(ctx, OffsetDateTime::now_utc())
                        .await?
                    {
                        return Err(Error::ActiveDeleteTask(guest_vmid));
                    }
                }
                let node = guest
                    .as_ref()
                    .map(|vm| vm.node.as_str())
                    .or(placed_node.as_deref());
                if let Some(node) = node
                    && ctx.pve.node_has_active_tasks(node, guest_vmid).await?
                {
                    return Err(Error::ActiveDeleteTask(guest_vmid));
                }

                let volumes = super::delete_volumes::detach_data_volumes(
                    ctx,
                    &mut tx,
                    id,
                    guest_vmid,
                    guest.is_some(),
                )
                .await?;
                let destroy = match (guest, &attempt) {
                    (Some(guest), Some(attempt)) if guest.config.contains_key("lock") => {
                        attempt.reclaim_guest(ctx, guest_vmid, id).await?
                    }
                    (Some(_), _) => ctx.pve.delete_vm(guest_vmid).await?,
                    (None, Some(attempt))
                        if ctx.pve.vmid_occupancy(guest_vmid).await?
                            == pve_client::VmidOccupancy::Occupied =>
                    {
                        attempt.reclaim_guest(ctx, guest_vmid, id).await?
                    }
                    (None, _) => None,
                };
                if let Some(upid) = destroy {
                    if task_kind(upid.as_str()) != Some("qmdestroy") {
                        return Err(pve_client::Error::InvalidUpid(upid.to_string()).into());
                    }
                    row::set_task_upid(&mut *tx, id, Some(upid.as_str())).await?;
                    // Commit before polling so a polling error or worker restart
                    // resumes this exact task. The next pass re-locks the VM.
                    tx.commit().await?;
                    continue;
                }
                if (restored || !volumes.is_empty())
                    && ctx.pve.vmid_occupancy(guest_vmid).await? != pve_client::VmidOccupancy::Free
                {
                    return Err(Error::UnconfirmedDestroy(guest_vmid));
                }
                volumes
            };
            volumes.finish(&mut tx, &ctx.pve).await?;

            if let Some(attempt) = attempt
                && let Some(upid) = attempt.free_disk(ctx, guest_vmid).await?
            {
                if task_kind(upid.as_str()) != Some("imgdel") {
                    return Err(pve_client::Error::InvalidUpid(upid.to_string()).into());
                }
                row::set_task_upid(&mut *tx, id, Some(upid.as_str())).await?;
                tx.commit().await?;
                continue;
            }

            sqlx::query("delete from virtual_machines where id = $1")
                .bind(id)
                .execute(&mut *tx)
                .await?;
            nephos_ipam::release_vmid_in(&mut tx, vmid).await?;
            tx.commit().await?;

            debug!(%id, vmid, "deleted the VM and released its VMID and address");
            return Ok(());
        }
    }
}
