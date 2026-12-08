//! VM lifecycle operations: start, stop, restart, delete, and power-state
//! sync from Proxmox (VM-07, MON-02).
//!
//! Every operation is idempotent (ARC-03): it re-checks the world before
//! doing work, checkpoints long Proxmox tasks in `pve_task_upid`, and is
//! safe to run any number of times. Start/stop/restart run as reconcile
//! operations driven by the VM's `desired_power` spec; delete releases the
//! VMID and the reserved address and keeps data volumes unless
//! `delete_with_vm` is set.

use std::time::Duration;

use nephos_core::operation::StepOutcome;
use nephos_core::provider::{Outcome, Step, WaitReason};
use nephos_core::resource::{Phase, Resource};
use pve_client::{PowerState, Upid};
use time::OffsetDateTime;
use tracing::{debug, warn};

use crate::error::{Error, Result};
use crate::row::{self, VmRow};
use crate::spec::{DesiredPower, VmPowerState, VmSpec, VmStatus};
use crate::{VmCtx, VmProvider};

/// How long one reconcile call may block on a Proxmox task before it
/// reschedules (the engine's job lease is 60 s).
#[cfg(not(test))]
const TASK_WAIT: Duration = Duration::from_secs(30);
/// Short in tests so a "still running" task times out quickly.
#[cfg(test)]
const TASK_WAIT: Duration = Duration::from_millis(150);
/// Reschedule delay while a Proxmox task keeps running.
const TASK_WAIT_AFTER: Duration = Duration::from_secs(15);
/// Proxmox ends a guest shutdown task itself after this many seconds.
const SHUTDOWN_TIMEOUT_SECS: u32 = 20;
/// How long one call waits for a graceful shutdown task. Kept under
/// [`TASK_WAIT`] so a call that falls back to a hard stop stays well inside
/// the engine's 60 s job lease: the hard stop is checkpointed, not awaited.
#[cfg(not(test))]
const GRACEFUL_WAIT: Duration = Duration::from_secs(25);
#[cfg(test)]
const GRACEFUL_WAIT: Duration = Duration::from_millis(100);
/// Reschedule delay while the VM is in a transitional power state.
const GUEST_POLL: Duration = Duration::from_secs(5);

/// The task type of a Proxmox UPID (`qmstart`, `qmstop`, ...).
fn task_kind(upid: &str) -> Option<&str> {
    upid.split(':').nth(5)
}

/// How a waited-on Proxmox task ended.
enum TaskEnd {
    Done,
    TimedOut,
    Failed(pve_client::Error),
}

fn wait(reason: impl Into<String>, after: Duration) -> Outcome {
    Outcome::Wait(WaitReason::new(reason.into()), after)
}

/// Syncs the observed power state and guest uptime from Proxmox into the row
/// and the resource. Called on every reconcile so the dashboard always shows
/// current power state and uptime (MON-02). Returns the Proxmox status, or
/// `None` when the VM is no longer known to Proxmox (in which case the power
/// state is left at `Stopped`).
pub(crate) async fn sync_power_state(
    ctx: &VmCtx,
    r: &mut Resource<VmSpec, VmStatus>,
    row: &mut VmRow,
) -> Result<Option<pve_client::VmStatus>> {
    let Some(_vm) = ctx.pve.find_vm(row.status.vmid).await? else {
        // The VM is gone from Proxmox (deleted externally or by a previous
        // delete). Treat it as stopped; never silently recreate it.
        if row.status.power_state != VmPowerState::Stopped {
            row.status.power_state = VmPowerState::Stopped;
            r.status.power_state = VmPowerState::Stopped;
        }
        return Ok(None);
    };
    let status = ctx.pve.vm_status(row.status.vmid).await?;
    super::provider::sync_power(r, row, status.power());
    // Uptime (MON-02) is the QEMU process uptime from `status/current`. It
    // only exists while the VM runs: clear it otherwise, and keep `None` when
    // Proxmox does not report it.
    let uptime = if status.power() == PowerState::Running {
        status.uptime.map(|u| u as f64)
    } else {
        None
    };
    row.status.uptime = uptime;
    r.status.uptime = uptime;
    Ok(Some(status))
}

impl VmProvider {
    // ---- power lifecycle: start -------------------------------------------

    /// Records that the start half of a restart is done: `desired_power` goes
    /// `restarting -> running` in the database (compare and set), so the next
    /// reconcile pass, which re-reads the row, does not restart again.
    async fn settle_restart(&self, ctx: &VmCtx, r: &mut Resource<VmSpec, VmStatus>) -> Result<()> {
        if r.spec.desired_power == DesiredPower::Restarting {
            row::set_desired_power(
                &ctx.pool,
                r.id.as_uuid(),
                DesiredPower::Restarting,
                DesiredPower::Running,
            )
            .await?;
            r.spec.desired_power = DesiredPower::Running;
        }
        Ok(())
    }

    /// Powers the VM on if it is not already running. Idempotent: an already
    /// running VM is a skipped step. The Proxmox start task is checkpointed
    /// in `pve_task_upid` so a crash resumes the same task (ARC-03).
    async fn step_start_lifecycle(
        &self,
        ctx: &VmCtx,
        r: &mut Resource<VmSpec, VmStatus>,
        row: &mut VmRow,
        _now: OffsetDateTime,
    ) -> Result<Outcome> {
        let id = r.id.as_uuid();
        // Checkpointed start task: after a crash, wait on the same UPID
        // instead of starting another (ARC-03).
        if let Some(upid) = &row.status.pve_task_upid {
            match ctx.pve.wait_task(&Upid::parse(upid)?, TASK_WAIT).await {
                Ok(()) => {}
                Err(pve_client::Error::TaskTimeout { .. }) => {
                    return Ok(wait("the start task is still running", TASK_WAIT_AFTER));
                }
                Err(e) => return Err(Error::Pve(e)),
            }
            row::set_task_upid(&ctx.pool, id, None).await?;
            row.status.pve_task_upid = None;
        }
        let status = ctx.pve.vm_status(row.status.vmid).await?;
        if status.power() == PowerState::Running {
            self.record_running(ctx, r, row).await?;
            return Ok(Outcome::Progress(Step {
                seq: 10,
                name: "start",
                outcome: StepOutcome::Skipped,
            }));
        }
        let Some(upid) = ctx.pve.start_vm(row.status.vmid).await? else {
            // Power said not-running, but start saw it running: stale read.
            let status = ctx.pve.vm_status(row.status.vmid).await?;
            if status.power() == PowerState::Running {
                self.record_running(ctx, r, row).await?;
                return Ok(Outcome::Progress(Step {
                    seq: 10,
                    name: "start",
                    outcome: StepOutcome::Skipped,
                }));
            }
            return Err(Error::VmGone {
                vmid: row.status.vmid,
            });
        };
        let upid = upid.to_string();
        row::set_task_upid(&ctx.pool, id, Some(&upid)).await?;
        row.status.pve_task_upid = Some(upid.clone());
        row::set_power(&ctx.pool, id, VmPowerState::Booting).await?;
        row.status.power_state = VmPowerState::Booting;
        r.status.power_state = VmPowerState::Booting;
        match ctx.pve.wait_task(&Upid::parse(&upid)?, TASK_WAIT).await {
            Ok(()) => {
                row::set_task_upid(&ctx.pool, id, None).await?;
                row.status.pve_task_upid = None;
                self.record_running(ctx, r, row).await?;
                Ok(Outcome::Progress(Step {
                    seq: 10,
                    name: "start",
                    outcome: StepOutcome::Ok,
                }))
            }
            Err(pve_client::Error::TaskTimeout { .. }) => {
                Ok(wait("the start task is still running", TASK_WAIT_AFTER))
            }
            Err(e) => Err(Error::Pve(e)),
        }
    }

    /// The VM is running: persist it and finish a pending restart.
    async fn record_running(
        &self,
        ctx: &VmCtx,
        r: &mut Resource<VmSpec, VmStatus>,
        row: &mut VmRow,
    ) -> Result<()> {
        // Settle first: a crash between the two writes then leaves a running
        // VM that is wanted running, never one that restarts again.
        self.settle_restart(ctx, r).await?;
        row::set_power(&ctx.pool, r.id.as_uuid(), VmPowerState::Running).await?;
        row.status.power_state = VmPowerState::Running;
        r.status.power_state = VmPowerState::Running;
        Ok(())
    }

    // ---- power lifecycle: stop --------------------------------------------

    /// Waits for a checkpointed Proxmox task. The checkpoint is cleared when
    /// the task ends (done or failed) so a retry issues the request again
    /// instead of waiting on the same dead task forever; on timeout the task
    /// is still running and the checkpoint stays.
    async fn finish_task(
        ctx: &VmCtx,
        row: &mut VmRow,
        id: uuid::Uuid,
        upid: &str,
        timeout: Duration,
    ) -> Result<TaskEnd> {
        match ctx.pve.wait_task(&Upid::parse(upid)?, timeout).await {
            Ok(()) => {
                Self::clear_task(ctx, row, id).await?;
                Ok(TaskEnd::Done)
            }
            Err(pve_client::Error::TaskTimeout { .. }) => Ok(TaskEnd::TimedOut),
            Err(e @ pve_client::Error::TaskFailed { .. }) => {
                Self::clear_task(ctx, row, id).await?;
                Ok(TaskEnd::Failed(e))
            }
            Err(e) => Err(Error::Pve(e)),
        }
    }

    async fn clear_task(ctx: &VmCtx, row: &mut VmRow, id: uuid::Uuid) -> Result<()> {
        row::set_task_upid(&ctx.pool, id, None).await?;
        row.status.pve_task_upid = None;
        Ok(())
    }

    async fn checkpoint_task(
        ctx: &VmCtx,
        row: &mut VmRow,
        id: uuid::Uuid,
        upid: &Upid,
    ) -> Result<String> {
        let upid = upid.to_string();
        row::set_task_upid(&ctx.pool, id, Some(&upid)).await?;
        row.status.pve_task_upid = Some(upid.clone());
        Ok(upid)
    }

    /// Powers the VM off if it is running. Idempotent: an already stopped VM
    /// is a skipped step. It first asks the guest to shut down (ACPI) and
    /// waits up to [`GRACEFUL_WAIT`]; if the guest does not power off in
    /// time, or the request fails, it falls back to a hard stop that
    /// overrules the shutdown. After a graceful wait the hard stop is only
    /// issued and checkpointed, the next call waits for it, so one call never
    /// blocks past the job lease. `stopped` is recorded only once a task has
    /// succeeded or Proxmox reports the VM stopped.
    async fn step_stop(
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
    async fn record_stopped(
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

    // ---- power lifecycle: desired vs observed -----------------------------

    /// Brings the observed power state in line with `desired_power`. Runs as
    /// the final reconcile step once the VM has been created
    /// (`Configured` condition true). Start, stop and restart are therefore
    /// idempotent reconcile operations rather than direct actions.
    pub(crate) async fn step_power(
        &self,
        ctx: &VmCtx,
        r: &mut Resource<VmSpec, VmStatus>,
        row: &mut VmRow,
        now: OffsetDateTime,
    ) -> Result<Outcome> {
        let desired = r.spec.desired_power;
        let observed = row.status.power_state;

        // A checkpointed start or stop task finishes first, whatever the
        // observed state looks like now: it may have just completed, and
        // deciding afresh would restart a VM whose restart is already done.
        if let Some(upid) = &row.status.pve_task_upid {
            match task_kind(upid) {
                Some("qmstart") => return self.step_start_lifecycle(ctx, r, row, now).await,
                Some("qmstop" | "qmshutdown") => return self.step_stop(ctx, r, row, now).await,
                _ => {}
            }
        }

        // Transitional states (provisioning, booting, paused, …): wait for
        // Proxmox to settle before deciding what to do.
        if !matches!(observed, VmPowerState::Running | VmPowerState::Stopped) {
            return Ok(wait(format!("the VM is {observed:?}"), GUEST_POLL));
        }

        match (desired, observed) {
            // Already at the desired power state: nothing to do.
            (DesiredPower::Running, VmPowerState::Running)
            | (DesiredPower::Stopped, VmPowerState::Stopped) => {
                r.phase = Phase::Ready;
                r.mark_observed();
                Ok(Outcome::Done)
            }
            // Start a stopped VM.
            (DesiredPower::Running, VmPowerState::Stopped) => {
                self.step_start_lifecycle(ctx, r, row, now).await
            }
            // Stop a running VM.
            (DesiredPower::Stopped, VmPowerState::Running) => {
                self.step_stop(ctx, r, row, now).await
            }
            // Restart: stop a running VM, then on the next pass start it and
            // clear the restart request.
            (DesiredPower::Restarting, VmPowerState::Running) => {
                self.step_stop(ctx, r, row, now).await
            }
            (DesiredPower::Restarting, VmPowerState::Stopped) => {
                // `step_start_lifecycle` flips `desired_power` to running in
                // the database once the VM is up (not before).
                let outcome = self.step_start_lifecycle(ctx, r, row, now).await?;
                if matches!(outcome, Outcome::Progress(_)) {
                    r.phase = Phase::Ready;
                    r.mark_observed();
                }
                Ok(outcome)
            }
            // `Resizing` / `Error` / `Provisioning` are transitional and were
            // handled above; anything else is already consistent.
            _ => {
                r.phase = Phase::Ready;
                r.mark_observed();
                Ok(Outcome::Done)
            }
        }
    }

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

#[cfg(test)]
mod tests;
