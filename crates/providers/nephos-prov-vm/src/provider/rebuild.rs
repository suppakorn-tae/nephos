//! The OS-disk rebuild (IMG-12): swap the boot disk of an existing VM for a
//! fresh copy of a build's template, in place. The VMID, name, MACs and IPs,
//! data volumes, security groups and login settings stay as they are.
//!
//! The steps run in order: `stopping`, `swapping`, `resizing`, `cleanup`,
//! `cloud-init`, `starting`. Each one writes `rebuild_step` before the Proxmox
//! call it guards and checks the live config first, so a crash or a retry
//! resumes without repeating work (ARC-03). The old boot disk is recorded in
//! `rebuild_old_volid` once, before any change, and it is the only volume the
//! cleanup ever frees.

use super::*;

mod disk;
mod finish;

/// One step of the rebuild, in the order they run.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum RebuildStep {
    Stopping,
    Swapping,
    Resizing,
    Cleanup,
    CloudInit,
    Starting,
}

impl RebuildStep {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Stopping => "stopping",
            Self::Swapping => "swapping",
            Self::Resizing => "resizing",
            Self::Cleanup => "cleanup",
            Self::CloudInit => "cloud-init",
            Self::Starting => "starting",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        [
            Self::Stopping,
            Self::Swapping,
            Self::Resizing,
            Self::Cleanup,
            Self::CloudInit,
            Self::Starting,
        ]
        .into_iter()
        .find(|step| step.name() == text)
    }

    fn next(self) -> Option<Self> {
        match self {
            Self::Stopping => Some(Self::Swapping),
            Self::Swapping => Some(Self::Resizing),
            Self::Resizing => Some(Self::Cleanup),
            Self::Cleanup => Some(Self::CloudInit),
            Self::CloudInit => Some(Self::Starting),
            Self::Starting => None,
        }
    }
}

impl VmProvider {
    /// Runs the rebuild when one is requested. `Ok(Some(outcome))`: return it
    /// from the reconcile. `Ok(None)`: no rebuild is pending (any more), go on
    /// with the normal steps.
    ///
    /// A failed rebuild step never goes through the create cleanup (which
    /// would free the address of a live VM): it fails the VM with the reason,
    /// keeps the columns, and the next reconcile resumes at the same step.
    pub(crate) async fn rebuild_gate(
        &self,
        ctx: &VmCtx,
        r: &mut Resource<VmSpec, VmStatus>,
        row: &mut VmRow,
        now: OffsetDateTime,
    ) -> Result<Option<Outcome>> {
        let Some(build) = row.rebuild.build_id else {
            return Ok(None);
        };
        if !condition_true(r, &ConditionType::Cloned) {
            return self.rebuild_before_create(ctx, row, build).await;
        }
        // A snapshot restore finishes first.
        if row.restore_snapshot_id.is_some() && !condition_true(r, &ConditionType::Ready) {
            return Ok(None);
        }
        match self.rebuild_step(ctx, r, row, build, now).await {
            Ok(outcome) => Ok(outcome),
            Err(Error::Pve(pve_client::Error::Locked { vmid, lock })) => Ok(Some(wait(
                format!("VM {vmid} is locked by Proxmox ({lock})"),
                TASK_WAIT_AFTER,
            ))),
            Err(error) if transient(&error) => {
                let (reason, _) = user_message(&error);
                Ok(Some(wait(
                    format!("{reason}; retrying"),
                    Duration::from_secs(30),
                )))
            }
            Err(error) => {
                tracing::warn!(%error, step = ?row.rebuild.step, "VM rebuild step failed");
                let (reason, hint) = user_message(&error);
                Ok(Some(Outcome::Failed(
                    nephos_core::provider::UserError::new(reason, hint),
                )))
            }
        }
    }

    /// A VM that was never created in Proxmox needs no rebuild: its
    /// `image_build_id` already points at the new build, so the normal create
    /// uses it. The request is cleared at once. While a clone is still in
    /// flight the request stays, and runs once the clone is done.
    async fn rebuild_before_create(
        &self,
        ctx: &VmCtx,
        row: &mut VmRow,
        build: Uuid,
    ) -> Result<Option<Outcome>> {
        if row.restore_snapshot_id.is_some() {
            return Ok(None);
        }
        let created = row.status.host_id.is_some()
            && (row.status.pve_task_upid.is_some()
                || ctx.pve.find_vm(row.status.vmid).await?.is_some());
        if !created {
            row::clear_rebuild(&ctx.pool, row.id, build).await?;
            row.rebuild = crate::spec::VmRebuild::default();
        }
        Ok(None)
    }

    /// Runs the step that is due. `Ok(None)` after the last step: the
    /// request is cleared and the normal reconcile continues.
    async fn rebuild_step(
        &self,
        ctx: &VmCtx,
        r: &mut Resource<VmSpec, VmStatus>,
        row: &mut VmRow,
        build: Uuid,
        now: OffsetDateTime,
    ) -> Result<Option<Outcome>> {
        let vmid = row.status.vmid;
        let Some(vm) = ctx.pve.find_vm(vmid).await? else {
            return Err(Error::VmGone { vmid });
        };
        // Snapshot takes leave no marker in the database: wait while Proxmox
        // holds a lock (snapshot, backup, clone).
        let status = ctx.pve.vm_status(vmid).await?;
        if let Some(lock) = status.lock.or_else(|| vm.config_str("lock")) {
            return Ok(Some(wait(
                format!("the VM is locked by Proxmox ({lock})"),
                TASK_WAIT_AFTER,
            )));
        }
        let step = match row.rebuild.step.as_deref() {
            None => RebuildStep::Stopping,
            Some(text) => RebuildStep::parse(text).ok_or_else(|| Error::BadRowValue {
                column: "rebuild_step",
                value: text.to_owned(),
            })?,
        };
        if row.rebuild.step.is_none() {
            // Nothing is changed until the template is known and fits.
            self.rebuild_preflight(ctx, row, build).await?;
        }
        // The checkpoint goes to Postgres before the Proxmox call it guards.
        if row.rebuild.step.as_deref() != Some(step.name()) {
            row::set_rebuild_step(&ctx.pool, row.id, step.name()).await?;
            row.rebuild.step = Some(step.name().to_owned());
        }
        let mut pending = self.rebuild_run_step(ctx, r, row, build, step, now).await;
        // The VM was started again after `stopping` (a user, or a Proxmox HA
        // restart). Stop it again, then resume the same step. The recorded
        // step and `rebuild_old_volid` stay as they are.
        if matches!(step, RebuildStep::Swapping | RebuildStep::Cleanup)
            && matches!(
                pending,
                Err(Error::Pve(pve_client::Error::NotStopped { .. }))
            )
        {
            tracing::warn!(
                step = step.name(),
                "the VM was started during the rebuild; stopping it again"
            );
            match self.step_stop(ctx, r, row, now).await? {
                Outcome::Progress(_) => {}
                other => return Ok(Some(other)),
            }
            pending = self.rebuild_run_step(ctx, r, row, build, step, now).await;
        }
        let pending = pending?;
        if pending.is_some() {
            return Ok(pending);
        }
        r.status = row.status.clone();
        let Some(next) = step.next() else {
            self.finish_rebuild(ctx, row, build).await?;
            row.rebuild = crate::spec::VmRebuild::default();
            return Ok(None);
        };
        row::set_rebuild_step(&ctx.pool, row.id, next.name()).await?;
        row.rebuild.step = Some(next.name().to_owned());
        Ok(Some(Outcome::Progress(Step {
            seq: 20 + step as u32,
            name: step.name(),
            outcome: StepOutcome::Ok,
        })))
    }

    /// Runs the work of one step; `Ok(None)` when it is done.
    async fn rebuild_run_step(
        &self,
        ctx: &VmCtx,
        r: &mut Resource<VmSpec, VmStatus>,
        row: &mut VmRow,
        build: Uuid,
        step: RebuildStep,
        now: OffsetDateTime,
    ) -> Result<Option<Outcome>> {
        match step {
            RebuildStep::Stopping => Ok(match self.step_stop(ctx, r, row, now).await? {
                Outcome::Progress(_) => None,
                other => Some(other),
            }),
            RebuildStep::Swapping => self.rebuild_swap(ctx, row, build).await,
            RebuildStep::Resizing => self.rebuild_resize(ctx, row).await,
            RebuildStep::Cleanup => self.rebuild_cleanup(ctx, row).await,
            RebuildStep::CloudInit => self.rebuild_cloud_init(ctx, r, row).await,
            RebuildStep::Starting => self.rebuild_start(ctx, r, row, now).await,
        }
    }

    /// Waits for the Proxmox task checkpointed in `pve_task_upid`. `Ok(None)`
    /// when there is none or it finished; the checkpoint is cleared when the
    /// task ends, so a failed task is asked for again, not waited on forever.
    async fn rebuild_wait_task(
        &self,
        ctx: &VmCtx,
        row: &mut VmRow,
        reason: &str,
    ) -> Result<Option<Outcome>> {
        let Some(upid) = row.status.pve_task_upid.clone() else {
            return Ok(None);
        };
        match ctx.pve.wait_task(&Upid::parse(&upid)?, TASK_WAIT).await {
            Err(pve_client::Error::TaskTimeout { .. }) => {
                return Ok(Some(wait(reason.to_owned(), TASK_WAIT_AFTER)));
            }
            Ok(()) => {}
            Err(error) => {
                row::set_task_upid(&ctx.pool, row.id, None).await?;
                row.status.pve_task_upid = None;
                return Err(Error::Pve(error));
            }
        }
        row::set_task_upid(&ctx.pool, row.id, None).await?;
        row.status.pve_task_upid = None;
        Ok(None)
    }

    /// Checkpoints a task, then waits for it.
    async fn rebuild_run_task(
        &self,
        ctx: &VmCtx,
        row: &mut VmRow,
        upid: &Upid,
        reason: &str,
    ) -> Result<Option<Outcome>> {
        row::set_task_upid(&ctx.pool, row.id, Some(upid.as_str())).await?;
        row.status.pve_task_upid = Some(upid.to_string());
        self.rebuild_wait_task(ctx, row, reason).await
    }
}
