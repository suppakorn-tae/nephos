//! Delete a VM while preserving independently owned data disks.

use super::*;

impl VmProvider {
    pub(crate) async fn delete_outcome(&self, ctx: &VmCtx, id: uuid::Uuid) -> Outcome {
        match self.delete_inner(ctx, id).await {
            Ok(()) => Outcome::Done,
            Err(Error::Volume(error @ nephos_prov_volume::Error::AttachmentDeletePending(_))) => {
                Outcome::Wait(WaitReason::new(error.to_string()), Duration::from_secs(5))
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
        let mut tx = ctx.pool.begin().await?;
        // Serialize deletion retries and prevent new attachment references
        // while the volume provider verifies and detaches the current set.
        let vmid: Option<i32> =
            sqlx::query_scalar("select vmid from virtual_machines where id = $1 for update")
                .bind(id)
                .fetch_optional(&mut *tx)
                .await?;
        let Some(vmid) = vmid else {
            return Ok(());
        };
        let guest_vmid = u32::try_from(vmid).map_err(|_| Error::BadRowValue {
            column: "vmid",
            value: vmid.to_string(),
        })?;

        let guest_exists = ctx.pve.find_vm(guest_vmid).await?.is_some();
        let volumes =
            super::delete_volumes::detach_data_volumes(ctx, &mut tx, id, guest_vmid, guest_exists)
                .await?;

        let task = if guest_exists {
            ctx.pve.delete_vm(guest_vmid).await?
        } else {
            None
        };
        if let Some(upid) = task {
            ctx.pve.wait_task(&upid, TASK_WAIT).await?;
        } else if !volumes.is_empty()
            && ctx.pve.vmid_occupancy(guest_vmid).await? != pve_client::VmidOccupancy::Free
        {
            return Err(Error::UnconfirmedDestroy(guest_vmid));
        }
        volumes.finish(&mut tx, &ctx.pve).await?;

        sqlx::query("delete from virtual_machines where id = $1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        nephos_ipam::release_vmid_in(&mut tx, vmid).await?;
        tx.commit().await?;

        debug!(%id, vmid, "deleted the VM and released its VMID and address");
        Ok(())
    }
}
