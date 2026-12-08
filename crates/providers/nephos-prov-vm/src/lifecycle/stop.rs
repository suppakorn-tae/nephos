//! Stopping a VM: graceful shutdown, hard stop fallback, recording the stopped state.

use super::*;

impl VmProvider {
    /// Powers the VM off if it is running. Idempotent: an already stopped VM
    /// is a skipped step. It first asks the guest to shut down (ACPI) and
    /// waits up to [`GRACEFUL_WAIT`]; if the guest does not power off in
    /// time, or the request fails, it falls back to a hard stop that
    /// overrules the shutdown. After a graceful wait the hard stop is only
    /// issued and checkpointed, the next call waits for it, so one call never
    /// blocks past the job lease. `stopped` is recorded only once a task has
    /// succeeded or Proxmox reports the VM stopped.
    pub(super) async fn step_stop(
        &self,
        ctx: &VmCtx,
        r: &mut Resource<VmSpec, VmStatus>,
        row: &mut VmRow,
        _now: OffsetDateTime,
    ) -> Result<Outcome> {
        let id = r.id.as_uuid();
        let vmid = row.status.vmid;
        let stop_step = |outcome| {
            Outcome::Progress(Step {
                seq: 11,
                name: "stop",
                outcome,
            })
        };
        // `hard`: the graceful attempt is over. `waited`: this call already
        // spent its inline wait on it.
        let mut hard = false;
        let mut waited = false;
        if let Some(upid) = row.status.pve_task_upid.clone() {
            if task_kind(&upid) == Some("qmshutdown") {
                match Self::finish_task(ctx, row, id, &upid, GRACEFUL_WAIT).await? {
                    TaskEnd::Done => {}
                    TaskEnd::TimedOut => {
                        warn!(%id, vmid, "guest did not shut down in time, forcing stop");
                        Self::clear_task(ctx, row, id).await?;
                        hard = true;
                        waited = true;
                    }
                    TaskEnd::Failed(e) => {
                        warn!(%id, vmid, error = %e, "guest shutdown failed, forcing stop");
                        hard = true;
                        waited = true;
                    }
                }
            } else {
                match Self::finish_task(ctx, row, id, &upid, TASK_WAIT).await? {
                    TaskEnd::Done => {}
                    TaskEnd::TimedOut => {
                        return Ok(wait("the stop task is still running", TASK_WAIT_AFTER));
                    }
                    // The task record is cleared, so the next retry asks again.
                    TaskEnd::Failed(e) => return Err(Error::Pve(e)),
                }
            }
        }
        let status = ctx.pve.vm_status(vmid).await?;
        if status.power() == PowerState::Stopped {
            self.record_stopped(ctx, r, row).await?;
            return Ok(stop_step(StepOutcome::Skipped));
        }
        if !hard {
            match ctx.pve.shutdown_vm(vmid, SHUTDOWN_TIMEOUT_SECS).await {
                Ok(Some(upid)) => {
                    let upid = Self::checkpoint_task(ctx, row, id, &upid).await?;
                    match Self::finish_task(ctx, row, id, &upid, GRACEFUL_WAIT).await? {
                        TaskEnd::Done => {
                            self.record_stopped(ctx, r, row).await?;
                            return Ok(stop_step(StepOutcome::Ok));
                        }
                        TaskEnd::TimedOut => {
                            warn!(%id, vmid, "guest did not shut down in time, forcing stop");
                            Self::clear_task(ctx, row, id).await?;
                            waited = true;
                        }
                        TaskEnd::Failed(e) => {
                            warn!(%id, vmid, error = %e, "guest shutdown failed, forcing stop");
                            waited = true;
                        }
                    }
                }
                Ok(None) => {}
                Err(e) => {
                    warn!(%id, vmid, error = %e, "graceful shutdown request failed, forcing stop");
                }
            }
        }
        let Some(upid) = ctx.pve.stop_vm(vmid).await? else {
            // Already stopped by the time we asked (racy read).
            let status = ctx.pve.vm_status(vmid).await?;
            if status.power() == PowerState::Stopped {
                self.record_stopped(ctx, r, row).await?;
                return Ok(stop_step(StepOutcome::Skipped));
            }
            return Err(Error::VmGone { vmid });
        };
        let upid = Self::checkpoint_task(ctx, row, id, &upid).await?;
        if waited {
            return Ok(wait("the forced stop is running", TASK_WAIT_AFTER));
        }
        match Self::finish_task(ctx, row, id, &upid, TASK_WAIT).await? {
            TaskEnd::Done => {
                self.record_stopped(ctx, r, row).await?;
                Ok(stop_step(StepOutcome::Ok))
            }
            TaskEnd::TimedOut => Ok(wait("the stop task is still running", TASK_WAIT_AFTER)),
            TaskEnd::Failed(e) => Err(Error::Pve(e)),
        }
    }

    /// The VM is stopped: persist it and drop the uptime.
    pub(super) async fn record_stopped(
        &self,
        ctx: &VmCtx,
        r: &mut Resource<VmSpec, VmStatus>,
        row: &mut VmRow,
    ) -> Result<()> {
        row::set_power(&ctx.pool, r.id.as_uuid(), VmPowerState::Stopped).await?;
        row.status.power_state = VmPowerState::Stopped;
        row.status.uptime = None;
        r.status.power_state = VmPowerState::Stopped;
        r.status.uptime = None;
        Ok(())
    }
}
