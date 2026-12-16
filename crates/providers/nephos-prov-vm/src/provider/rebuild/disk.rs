//! The rebuild steps that touch disks and the guest: check the template,
//! swap the boot disk, grow it, free the old one, write cloud-init, start.

use super::*;
use crate::cloudinit::cloud_init;
use crate::spec::DesiredPower;

/// The storage a volume ID lives on (`local-lvm:vm-1-disk-0` is `local-lvm`).
fn storage_of(volid: &str) -> &str {
    volid.split_once(':').map_or(volid, |(storage, _)| storage)
}

impl VmProvider {
    /// Before any change: the VM must have no snapshots, the build's template must exist and its disk must
    /// fit the VM's boot disk size, or the rebuild fails with nothing touched.
    pub(super) async fn rebuild_preflight(
        &self,
        ctx: &VmCtx,
        row: &VmRow,
        build: Uuid,
    ) -> Result<()> {
        // A snapshot keeps the old disk alive, so the cleanup could not free it.
        let snapshots = ctx.pve.list_snapshots(row.status.vmid).await?;
        if snapshots.iter().any(|s| s.name != "current") {
            return Err(Error::RebuildSnapshots);
        }
        let Some((template_vmid, _)) =
            template::template_for_build(&ctx.pool, &row.status, build).await?
        else {
            return Err(Error::NoTemplate);
        };
        let Some(template) = ctx.pve.find_vm(template_vmid).await? else {
            return Err(Error::NoTemplate);
        };
        let Some(disk) = ctx.pve.boot_disk(template_vmid).await? else {
            return Err(Error::NoTemplate);
        };
        let volumes = ctx
            .pve
            .storage_content(&template.node, storage_of(&disk.volid), None)
            .await?;
        let size = volumes.iter().find(|v| v.volid == disk.volid);
        if let Some(gib) = disk_gib(size)
            && gib > row.spec.boot_disk_gib
        {
            return Err(Error::DiskTooSmall(gib));
        }
        Ok(())
    }

    /// `swapping`: record the old boot disk once, then import the template's
    /// disk in its place. Proxmox keeps the old disk as an `unusedN` entry.
    /// The import is sent only while the live boot disk is still the recorded
    /// one, so a retry never imports twice.
    pub(super) async fn rebuild_swap(
        &self,
        ctx: &VmCtx,
        row: &mut VmRow,
        build: Uuid,
    ) -> Result<Option<Outcome>> {
        let reason = "the boot disk swap is still running";
        if let Some(outcome) = self.rebuild_wait_task(ctx, row, reason).await? {
            return Ok(Some(outcome));
        }
        let vmid = row.status.vmid;
        let Some(boot) = ctx.pve.boot_disk(vmid).await? else {
            return Err(Error::RebuildState("the VM has no boot disk"));
        };
        let old = match row.rebuild.old_volid.clone() {
            Some(old) => old,
            None => {
                let recorded = row::record_rebuild_old_volid(&ctx.pool, row.id, &boot.volid)
                    .await?
                    .ok_or(Error::RebuildState("the rebuild request is gone"))?;
                row.rebuild.old_volid = Some(recorded.clone());
                recorded
            }
        };
        if boot.volid != old {
            return Ok(None);
        }
        let Some((template_vmid, storage)) =
            template::template_for_build(&ctx.pool, &row.status, build).await?
        else {
            return Err(Error::NoTemplate);
        };
        if let Some(upid) = ctx
            .pve
            .replace_boot_disk(vmid, &old, template_vmid, &storage)
            .await?
            && let Some(outcome) = self.rebuild_run_task(ctx, row, &upid, reason).await?
        {
            return Ok(Some(outcome));
        }
        match ctx.pve.boot_disk(vmid).await? {
            Some(after) if after.volid != old => Ok(None),
            _ => Err(Error::RebuildState("the boot disk was not replaced")),
        }
    }

    /// `resizing`: grow the new boot disk to `boot_disk_gib`. A disk that is already that size
    /// needs nothing.
    pub(super) async fn rebuild_resize(
        &self,
        ctx: &VmCtx,
        row: &mut VmRow,
    ) -> Result<Option<Outcome>> {
        let vmid = row.status.vmid;
        let (Some(vm), Some(boot)) = (ctx.pve.find_vm(vmid).await?, ctx.pve.boot_disk(vmid).await?)
        else {
            return Err(Error::RebuildState("the VM has no boot disk"));
        };
        if row.rebuild.old_volid.as_deref() == Some(boot.volid.as_str()) {
            return Err(Error::RebuildState("the boot disk was not replaced"));
        }
        let volumes = ctx
            .pve
            .storage_content(&vm.node, storage_of(&boot.volid), None)
            .await?;
        let Some(current) = disk_gib(volumes.iter().find(|v| v.volid == boot.volid)) else {
            return Err(Error::RebuildState(
                "the size of the new boot disk is unknown",
            ));
        };
        let want = row.spec.boot_disk_gib;
        if current > want {
            return Err(Error::DiskTooSmall(current));
        }
        if current < want {
            let size = u32::try_from(want).map_err(|_| Error::BadRowValue {
                column: "boot_disk_gib",
                value: want.to_string(),
            })?;
            let reason = "the boot disk is being grown";
            // Proxmox's resize call, to the absolute size: a retry ends at the same size.
            if let Some(upid) = ctx.pve.resize_boot_disk(vmid, &boot.key, size).await?
                && let Some(outcome) = self.rebuild_run_task(ctx, row, &upid, reason).await?
            {
                return Ok(Some(outcome));
            }
        }
        Ok(None)
    }

    /// `cleanup`: free the old boot disk, and only that volume: the one equal
    /// to `rebuild_old_volid`, which must be an `unusedN` entry of this VM.
    /// Already gone is done.
    pub(super) async fn rebuild_cleanup(
        &self,
        ctx: &VmCtx,
        row: &mut VmRow,
    ) -> Result<Option<Outcome>> {
        let reason = "the old boot disk is still being removed";
        if let Some(outcome) = self.rebuild_wait_task(ctx, row, reason).await? {
            return Ok(Some(outcome));
        }
        let Some(old) = row.rebuild.old_volid.clone() else {
            return Err(Error::RebuildState("the old boot disk was never recorded"));
        };
        match ctx.pve.delete_unused_volume(row.status.vmid, &old).await? {
            Some(upid) => self.rebuild_run_task(ctx, row, &upid, reason).await,
            None => Ok(None),
        }
    }

    /// `cloud-init`: apply the VM's current cloud-init settings (user, keys,
    /// hostname, network; never the vendor data reference), then write the
    /// cloud-init drive again, so the fresh OS runs first boot. The MACs and
    /// addresses come from the same rows, so they do not change.
    pub(super) async fn rebuild_cloud_init(
        &self,
        ctx: &VmCtx,
        r: &Resource<VmSpec, VmStatus>,
        row: &VmRow,
    ) -> Result<Option<Outcome>> {
        let vmid = row.status.vmid;
        let Some(vm) = ctx.pve.find_vm(vmid).await? else {
            return Err(Error::VmGone { vmid });
        };
        let input = self.cloud_init_input(ctx, r, row, false).await?;
        let (set, delete) = cloud_init(&input);
        let mut update = VmConfigUpdate::new();
        for (key, value) in set {
            // The password is masked in the config and cannot be compared.
            if key != "cicustom"
                && (key == "cipassword" || vm.config_str(&key).as_ref() != Some(&value))
            {
                update = update.set(&key, value);
            }
        }
        for key in delete {
            if vm.config.contains_key(&key) {
                update = update.delete(&key);
            }
        }
        if !update_is_empty(&update) {
            ctx.pve.set_vm_config(vmid, &update).await?;
        }
        ctx.pve.regenerate_cloudinit(vmid).await?;
        Ok(None)
    }

    /// `starting`: start the VM when it should be running; a VM that was
    /// stopped stays stopped. A VM that never became ready is left for the
    /// create flow to start after its own configure and cloud-init steps.
    pub(super) async fn rebuild_start(
        &self,
        ctx: &VmCtx,
        r: &mut Resource<VmSpec, VmStatus>,
        row: &mut VmRow,
        now: OffsetDateTime,
    ) -> Result<Option<Outcome>> {
        if !condition_true(r, &ConditionType::Ready)
            || row.spec.desired_power == DesiredPower::Stopped
        {
            return Ok(None);
        }
        match self.step_start_lifecycle(ctx, r, row, now).await? {
            Outcome::Progress(_) => Ok(None),
            other => Ok(Some(other)),
        }
    }
}
