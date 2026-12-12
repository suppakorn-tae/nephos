//! Delete a VM while preserving independently owned data disks.

use super::*;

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
            let vm: Option<(i32, Option<String>, Option<String>, bool)> = sqlx::query_as(
                "select v.vmid, v.pve_task_upid, h.pve_node, v.restore_snapshot_id is not null
                 from virtual_machines v left join hosts h on h.id = v.host_id
                 where v.id = $1 for update of v",
            )
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
            let Some((vmid, checkpoint, placed_node, restored)) = vm else {
                return Ok(());
            };
            let guest_vmid = u32::try_from(vmid).map_err(|_| Error::BadRowValue {
                column: "vmid",
                value: vmid.to_string(),
            })?;

            if let Some(upid) = checkpoint.as_deref()
                && restored
                && task_kind(upid) == Some("qmclone")
            {
                match ctx.pve.wait_task(&Upid::parse(upid)?, TASK_WAIT).await {
                    Ok(()) | Err(pve_client::Error::TaskFailed { .. }) => {}
                    Err(error) => return Err(error.into()),
                }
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
                if restored && guest.is_none() {
                    // PVE records a qmclone task under its source VMID,
                    // before the destination is visible in the pool.
                    let source: Option<(i32, String)> = sqlx::query_as(
                        "select src.vmid, h.pve_node from virtual_machines dest
                         join snapshots s on s.id = dest.restore_snapshot_id
                         join virtual_machines src on src.id = s.vm_id
                         join hosts h on h.id = src.host_id where dest.id = $1",
                    )
                    .bind(id)
                    .fetch_optional(&mut *tx)
                    .await?;
                    if let Some((source, node)) = source {
                        let source = u32::try_from(source)
                            .map_err(|_| Error::SnapshotRestore("invalid source VMID"))?;
                        if ctx.pve.node_has_active_tasks(&node, source).await? {
                            return Err(Error::ActiveDeleteTask(source));
                        }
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
                if guest.is_some()
                    && let Some(upid) = ctx.pve.delete_vm(guest_vmid).await?
                {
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
