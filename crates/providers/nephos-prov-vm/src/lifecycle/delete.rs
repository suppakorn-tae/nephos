//! Deleting a VM and releasing its VMID, address and volumes.

use super::*;

impl VmProvider {
    // ---- delete -----------------------------------------------------------

    /// Removes the VM from Proxmox, then in one transaction frees what the
    /// resource holds in the database. Retry-safe at every point:
    ///
    /// - the Proxmox phase re-reads the world (a missing VM is done);
    /// - the database phase is one transaction, so a failure leaves nothing
    ///   half-done and the retry (which still finds the row) repeats it;
    /// - the row is removed last inside that transaction, together with the
    ///   `delete_with_vm` volumes (through their `resources` rows), the
    ///   detached kept volumes and the VMID.
    ///
    /// Data volumes are kept unless `delete_with_vm` is set. Deleting the VM
    /// in Proxmox purges every disk in its config, so a kept volume that is
    /// still attached there makes the delete fail closed
    /// ([`Error::KeptVolumeAttached`]); there is no detach code yet (#69).
    /// The VMID comes from the row. A missing row means an earlier call
    /// finished (the Proxmox phase ran first and the VMID was released in the
    /// same transaction as the row), so there is nothing to do, and nothing
    /// may be touched: the VMID may already belong to another VM.
    pub(crate) async fn delete_inner(&self, ctx: &VmCtx, id: uuid::Uuid) -> Result<()> {
        let Some(row) = row::load(&ctx.pool, id).await? else {
            return Ok(());
        };
        let vmid = row.status.vmid;

        // Proxmox phase. A VM that was never cloned, or is already gone, is
        // skipped: delete works from every state.
        if let Some(vm) = ctx.pve.find_vm(vmid).await? {
            let kept: Vec<(uuid::Uuid, i16)> = sqlx::query_as(
                "select id, scsi_slot from volumes \
                 where vm_id = $1 and not delete_with_vm and scsi_slot is not null",
            )
            .bind(id)
            .fetch_all(&ctx.pool)
            .await?;
            for (volume, slot) in kept {
                let key = format!("scsi{slot}");
                if vm.config.contains_key(&key) {
                    return Err(Error::KeptVolumeAttached {
                        vmid,
                        volume,
                        slot: key,
                    });
                }
            }
            let status = ctx.pve.vm_status(vmid).await?;
            if status.power() == PowerState::Running
                && let Some(upid) = ctx.pve.stop_vm(vmid).await?
            {
                ctx.pve.wait_task(&upid, TASK_WAIT).await?;
            }
            if let Some(upid) = ctx.pve.delete_vm(vmid).await? {
                ctx.pve.wait_task(&upid, TASK_WAIT).await?;
            }
        }

        // Database phase: all or nothing.
        let mut tx = ctx.pool.begin().await?;
        // Volumes flagged `delete_with_vm` go with the VM: delete their
        // `resources` rows, which cascades to the `volumes` subtype rows.
        sqlx::query(
            "delete from resources where id in \
             (select id from volumes where vm_id = $1 and delete_with_vm)",
        )
        .bind(id)
        .execute(&mut *tx)
        .await?;
        // Kept volumes survive as detached volumes; `vm_id` and `scsi_slot`
        // must be null together (volumes_slot_iff_attached).
        sqlx::query("update volumes set vm_id = null, scsi_slot = null where vm_id = $1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        // The row last. Removing it frees the reserved address (a column of
        // this row) and the VMID reference, so the VMID can be released.
        sqlx::query("delete from virtual_machines where id = $1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        // The VMID goes back to IPAM inside this transaction, so the release
        // commits or rolls back with the rest.
        nephos_ipam::release_vmid_in(
            &mut tx,
            i32::try_from(vmid).map_err(|_| Error::BadRowValue {
                column: "vmid",
                value: vmid.to_string(),
            })?,
        )
        .await?;
        tx.commit().await?;

        debug!(%id, vmid, "deleted the VM and released its VMID and address");
        Ok(())
    }
}
