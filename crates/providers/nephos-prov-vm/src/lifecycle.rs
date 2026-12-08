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
mod tests {
    use super::*;
    use std::collections::{HashMap, VecDeque};
    use std::net::SocketAddr;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use axum::{
        Router,
        body::Bytes,
        extract::State,
        http::{HeaderMap, Method, StatusCode, Uri},
        response::{IntoResponse, Response},
    };
    use nephos_core::ids::{ProjectId, ResourceId};
    use nephos_core::kinds::Kind;
    use nephos_core::operation::StepOutcome;
    use nephos_core::provider::Outcome;
    use nephos_store::{Database, TestDatabase};
    use serde_json::{Value, json};
    use tokio::net::TcpListener;
    use uuid::Uuid;

    const TAG: &str = "nephos-managed";
    const NODE: &str = "node-1";
    const UPID: &str = "UPID:node-1:0003A2F1:00F4B5C2:6750A1B3:qmstart:10001:nephos@pve!panel:";

    /// A minimal fake Proxmox server answering (method, path) routes, like the
    /// pve-client `common::Fake` but self-contained for this crate's tests.
    #[derive(Clone, Default)]
    struct FakePve {
        inner: Arc<Mutex<FakePveInner>>,
    }

    #[derive(Clone, Default)]
    struct FakePveInner {
        log: Vec<Req>,
        routes: HashMap<(String, String), VecDeque<(u16, Value)>>,
        /// A guest that ignores ACPI: `status/shutdown` does not flip the power state.
        hold_shutdown: bool,
    }

    #[derive(Clone)]
    struct Req {
        method: Method,
        path: String,
        body: String,
    }

    impl FakePve {
        async fn start() -> (Self, SocketAddr) {
            let inner = Arc::new(Mutex::new(FakePveInner::default()));
            let app = Router::new()
                .fallback(Self::handler)
                .with_state(inner.clone());
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            (Self { inner }, addr)
        }

        fn on(&self, method: &str, path: &str, data: Value) -> &Self {
            self.on_status(method, path, 200, json!({ "data": data }))
        }

        fn on_status(&self, method: &str, path: &str, status: u16, body: Value) -> &Self {
            self.inner.lock().unwrap().routes.insert(
                (method.to_owned(), path.to_owned()),
                VecDeque::from([(status, body)]),
            );
            self
        }

        async fn handler(
            State(state): State<Arc<Mutex<FakePveInner>>>,
            method: Method,
            uri: Uri,
            headers: HeaderMap,
            body: Bytes,
        ) -> Response {
            let _ = headers;
            let body = String::from_utf8_lossy(&body).into_owned();
            let path = uri
                .path()
                .strip_prefix("/api2/json")
                .unwrap_or(uri.path())
                .to_owned();
            state.lock().unwrap().log.push(Req {
                method: method.clone(),
                path: path.clone(),
                body,
            });
            let mut guard = state.lock().unwrap();
            // Model Proxmox: a power POST flips what `status/current` reports.
            if method == Method::POST
                && let Some(base) = path
                    .strip_suffix("/status/start")
                    .or(path.strip_suffix("/status/reboot"))
            {
                let body = json!({"data": {"status": "running", "qmpstatus": "running", "uptime": 100u64}});
                let cur = format!("{base}/status/current");
                guard
                    .routes
                    .insert(("GET".to_owned(), cur), VecDeque::from([(200, body)]));
            } else if method == Method::POST
                && let Some(base) = path.strip_suffix("/status/stop").or(path
                    .strip_suffix("/status/shutdown")
                    .filter(|_| {
                        // Only an accepted request powers the guest off.
                        let accepted = guard
                            .routes
                            .get(&("POST".to_owned(), path.clone()))
                            .and_then(|a| a.front())
                            .is_some_and(|(st, _)| *st == 200);
                        accepted && !guard.hold_shutdown
                    }))
            {
                let body =
                    json!({"data": {"status": "stopped", "qmpstatus": "stopped", "uptime": null}});
                let cur = format!("{base}/status/current");
                guard
                    .routes
                    .insert(("GET".to_owned(), cur), VecDeque::from([(200, body)]));
            }
            // Model Proxmox: once the VM is deleted it is no longer in the pool.
            if method == Method::DELETE && path.contains("/qemu/") {
                guard.routes.insert(
                    ("GET".to_owned(), "/pools/nephos".to_owned()),
                    VecDeque::from([(200, json!({"data": {"members": []}}))]),
                );
            }
            let key = (method.to_string(), path.clone());
            match guard.routes.get_mut(&key) {
                Some(answers) => {
                    let (status, body) = if answers.len() > 1 {
                        answers.pop_front().unwrap()
                    } else {
                        answers.front().cloned().unwrap()
                    };
                    (StatusCode::from_u16(status).unwrap(), axum::Json(body)).into_response()
                }
                None => (
                    StatusCode::NOT_IMPLEMENTED,
                    axum::Json(json!({"message": format!("no route for {method} {path}")})),
                )
                    .into_response(),
            }
        }

        fn hold_shutdown(&self) -> &Self {
            self.inner.lock().unwrap().hold_shutdown = true;
            self
        }

        fn mutation_count(&self) -> usize {
            self.inner
                .lock()
                .unwrap()
                .log
                .iter()
                .filter(|r| r.method != Method::GET)
                .count()
        }

        fn mutations(&self) -> Vec<Req> {
            self.inner
                .lock()
                .unwrap()
                .log
                .iter()
                .filter(|r| r.method != Method::GET)
                .cloned()
                .collect()
        }
    }

    /// A test database, or `None` when no test Postgres is reachable.
    async fn test_db() -> Option<(TestDatabase, Database)> {
        let test = match TestDatabase::new().await {
            Ok(t) => t,
            Err(e) => {
                eprintln!("nephos-prov-vm: no test Postgres: {e}");
                return None;
            }
        };
        match Database::connect(test.url()).await {
            Ok(db) => Some((test, db)),
            Err(e) => {
                eprintln!("nephos-prov-vm: cannot migrate test database: {e}");
                None
            }
        }
    }

    fn now() -> OffsetDateTime {
        OffsetDateTime::now_utc()
    }

    /// Seeds every table a `virtual_machines` row needs and returns `(id, vmid)`.
    async fn seed_vm(pool: &sqlx::PgPool) -> (Uuid, u32) {
        let project: (Uuid,) =
            sqlx::query_as("insert into projects (name) values ($1) returning id")
                .bind("test-project")
                .fetch_one(pool)
                .await
                .expect("insert project");

        sqlx::query("insert into resource_kinds (kind, service, display_name) values ('vm', 'compute', 'Virtual Machine') on conflict do nothing")
            .execute(pool)
            .await
            .expect("insert resource kind vm");
        sqlx::query("insert into resource_kinds (kind, service, display_name) values ('vpc', 'network', 'VPC') on conflict do nothing")
            .execute(pool)
            .await
            .expect("insert resource kind vpc");
        sqlx::query("insert into resource_kinds (kind, service, display_name) values ('subnet', 'network', 'Subnet') on conflict do nothing")
            .execute(pool)
            .await
            .expect("insert resource kind subnet");

        let vpc_id = Uuid::now_v7();
        sqlx::query(
            "insert into resources (id, project_id, kind, name) values ($1, $2, 'vpc', 'vpc-1')",
        )
        .bind(vpc_id)
        .bind(project.0)
        .execute(pool)
        .await
        .expect("insert vpc resource");
        sqlx::query(
            "insert into vpcs (id, kind, vrf_vni, sdn_zone) values ($1, 'vpc', 1, 'zone1')",
        )
        .bind(vpc_id)
        .execute(pool)
        .await
        .expect("insert vpc");

        let subnet_id = Uuid::now_v7();
        sqlx::query(
            "insert into resources (id, project_id, kind, name) values ($1, $2, 'subnet', 'subnet-1')",
        )
        .bind(subnet_id)
        .bind(project.0)
        .execute(pool)
        .await
        .expect("insert subnet resource");
        sqlx::query(
            "insert into subnets (id, kind, vpc_id, cidr, vni, vnet_id) values ($1, 'subnet', $2, '172.16.5.0/24', 101, 'nxsub1')",
        )
        .bind(subnet_id)
        .bind(vpc_id)
        .execute(pool)
        .await
        .expect("insert subnet");

        let host_id = Uuid::now_v7();
        sqlx::query(
            "insert into hosts (id, name, pve_node, cpu_threads, memory_mib) values ($1, 'node-1', 'node-1', 16, 32768)",
        )
        .bind(host_id)
        .execute(pool)
        .await
        .expect("insert host");

        let storage_class_id = Uuid::now_v7();
        sqlx::query("insert into storage_classes (id, name) values ($1, 'fast')")
            .bind(storage_class_id)
            .execute(pool)
            .await
            .expect("insert storage class");

        let storage_id = Uuid::now_v7();
        sqlx::query(
            "insert into host_storages (id, host_id, pve_storage, storage_class_id) values ($1, $2, 'local-lvm', $3)",
        )
        .bind(storage_id)
        .bind(host_id)
        .bind(storage_class_id)
        .execute(pool)
        .await
        .expect("insert host storage");

        let release_id = Uuid::now_v7();
        sqlx::query("insert into image_releases (id, distro, release, codename, display_name, offered) values ($1, 'ubuntu', '24.04', 'noble', 'Ubuntu 24.04', true)")
            .bind(release_id)
            .execute(pool)
            .await
            .expect("insert image release");

        sqlx::query(
            "insert into vmids (vmid, purpose) values (9001, 'template') on conflict do nothing",
        )
        .execute(pool)
        .await
        .expect("insert template vmid");

        let image_build_id = Uuid::now_v7();
        sqlx::query(
            "insert into image_builds (id, release_id, serial, reason, test_result, nas_volid, template_vmid) values ($1, $2, '1', 'manual', 'full', 'nas:import/u.qcow2', 9001)",
        )
        .bind(image_build_id)
        .bind(release_id)
        .execute(pool)
        .await
        .expect("insert image build");

        sqlx::query(
            "insert into vmids (vmid, purpose) values (10001, 'vm') on conflict do nothing",
        )
        .execute(pool)
        .await
        .expect("insert vmid");

        let id = Uuid::now_v7();
        let mac = crate::mac::MacAddress::from_uuid(id);
        sqlx::query(
            "insert into resources (id, project_id, kind, name) values ($1, $2, 'vm', 'web-1')",
        )
        .bind(id)
        .bind(project.0)
        .execute(pool)
        .await
        .expect("insert vm resource");

        sqlx::query(
            "insert into virtual_machines (id, kind, vmid, subnet_id, host_id, image_build_id, boot_storage_class_id, boot_storage_id, vcpu, memory_mib, boot_disk_gib, cpu_type, mac_address, private_ip, login_user, power_state, desired_power, pve_task_upid) \
             values ($1, 'vm', 10001, $2, $3, $4, $5, $6, 2, 4096, 20, 'x86-64-v3', $7::macaddr, '172.16.5.2', 'ubuntu', 'stopped', 'running', null)",
        )
        .bind(id)
        .bind(subnet_id)
        .bind(host_id)
        .bind(image_build_id)
        .bind(storage_class_id)
        .bind(storage_id)
        .bind(mac.as_str())
        .execute(pool)
        .await
        .expect("insert virtual machine");

        (id, 10001)
    }

    fn client_for(addr: SocketAddr) -> pve_client::PveClient {
        let mut cfg =
            pve_client::Config::new(&format!("http://{addr}"), "nephos@pve!panel", "secret")
                .unwrap();
        cfg.task_poll_interval = Duration::from_millis(5);
        pve_client::PveClient::new(cfg).unwrap()
    }

    // ---- fake pve route helpers ------------------------------------------

    fn vm_config(f: &FakePve, vmid: u32) -> &FakePve {
        f.on(
            "GET",
            &format!("/nodes/{NODE}/qemu/{vmid}/config"),
            json!({"name": format!("vm-{vmid}"), "cores": 2, "tags": TAG}),
        )
        .on(
            "GET",
            &format!("/nodes/{NODE}/qemu/{vmid}/status/current"),
            json!({"status": "stopped", "qmpstatus": "stopped", "uptime": null}),
        )
    }

    fn vm_status_running(f: &FakePve, vmid: u32) -> &FakePve {
        f.on(
            "GET",
            &format!("/nodes/{NODE}/qemu/{vmid}/status/current"),
            json!({"status": "running", "qmpstatus": "running", "uptime": 100u64}),
        )
    }

    fn pool_member(f: &FakePve, vmid: u32) -> &FakePve {
        f.on("GET", "/pools/nephos", json!({"members": [{"id": format!("qemu/{vmid}"), "type": "qemu", "vmid": vmid, "node": NODE}]}))
    }

    fn task_ok(f: &FakePve) -> &FakePve {
        // Any task status poll ends stopped/OK.
        f.on(
            "GET",
            &format!("/nodes/{NODE}/tasks/{UPID}/status"),
            json!({"status": "stopped", "exitstatus": "OK"}),
        )
    }

    /// A resource whose `desired_power` is `running` and whose row says stopped.
    fn stopped_resource(id: Uuid) -> Resource<VmSpec, VmStatus> {
        Resource::new(
            ResourceId::from_uuid(id),
            ProjectId::new(),
            Kind::Vm,
            "web-1",
            None,
            VmSpec {
                project_id: ProjectId::new(),
                image_build_id: Uuid::now_v7(),
                subnet_id: Uuid::now_v7(),
                shape_id: None,
                vcpu: 2,
                memory_mib: 4096,
                boot_disk_gib: 20,
                boot_storage_class_id: Uuid::now_v7(),
                cpu_type: crate::spec::CpuType::X86_64_V3,
                cpu_limit: None,
                cpu_units: None,
                login_user: "ubuntu".into(),
                password_login: false,
                package_upgrade: true,
                serial_console: true,
                pinned_host_id: None,
                desired_power: DesiredPower::Running,
            },
            VmStatus {
                vmid: 10001,
                host_id: Some(Uuid::now_v7()),
                boot_storage_id: Some(Uuid::now_v7()),
                mac_address: crate::mac::MacAddress::from_uuid(id).to_string(),
                private_ip: Some("172.16.5.2/32".into()),
                power_state: VmPowerState::Stopped,
                needs_restart: false,
                pve_task_upid: None,
                uptime: None,
            },
            None,
            now(),
        )
        .expect("valid resource")
    }

    // ---- cloud-init ------------------------------------------------------

    #[tokio::test]
    async fn cloud_init_sends_login_keys_and_password_hash() {
        let Some((_test, db)) = test_db().await else {
            return;
        };
        let pool = db.pool();
        let (f, addr) = FakePve::start().await;
        let vmid = 10001u32;
        let (id, _) = seed_vm(pool).await;
        for (fp, key) in [
            ("SHA256:a", "ssh-ed25519 AAAA test@nephos"),
            ("SHA256:b", "ssh-rsa BBBB other@nephos"),
        ] {
            sqlx::query(
                "insert into vm_ssh_keys (vm_id, fingerprint, public_key, source) \
                 values ($1, $2, $3, 'uploaded')",
            )
            .bind(id)
            .bind(fp)
            .bind(key)
            .execute(pool)
            .await
            .expect("insert key");
        }
        sqlx::query(
            "update virtual_machines set password_hash = $2, password_login = true where id = $1",
        )
        .bind(id)
        .bind("$6$salt$hashvalue")
        .execute(pool)
        .await
        .expect("set hash");
        pool_member(&f, vmid);
        vm_config(&f, vmid);
        f.on(
            "PUT",
            &format!("/nodes/{NODE}/qemu/{vmid}/config"),
            Value::Null,
        );
        let ctx = VmCtx::new(pool.clone(), client_for(addr));
        let vm = ctx.pve.find_vm(vmid).await.expect("find").expect("vm");
        let mut row = row::load(pool, id).await.expect("load").expect("row");
        let mut r = stopped_resource(id);

        let outcome = VmProvider
            .step_cloud_init(&ctx, &mut r, &mut row, &vm, now())
            .await
            .expect("cloud-init");
        assert!(matches!(outcome, Outcome::Progress(step) if step.name == "cloud-init"));

        let puts: Vec<Req> = f
            .mutations()
            .into_iter()
            .filter(|q| q.method == Method::PUT)
            .collect();
        assert_eq!(puts.len(), 1, "one config write");
        let body = &puts[0].body;
        assert!(body.contains("ciuser=ubuntu"), "{body}");
        assert!(
            body.contains("sshkeys=ssh-ed25519%2520AAAA%2520test%2540nephos%250Assh-rsa%2520BBBB"),
            "both keys, one per line, URL-encoded: {body}"
        );
        assert!(
            body.contains("cipassword=%246%24salt%24hashvalue"),
            "{body}"
        );
    }

    // ---- start -----------------------------------------------------------

    #[tokio::test]
    async fn start_is_idempotent() {
        let Some((_test, db)) = test_db().await else {
            return;
        };
        let pool = db.pool();
        let (f, addr) = FakePve::start().await;
        let pve = client_for(addr);
        let vmid = 10001u32;
        let (id, _) = seed_vm(pool).await;
        let ctx = VmCtx::new(pool.clone(), pve.clone());

        // VM is stopped; Proxmox reports stopped.
        pool_member(&f, vmid);
        vm_config(&f, vmid);
        // start_vm returns a task; waiting on it ends OK.
        f.on(
            "POST",
            &format!("/nodes/{NODE}/qemu/{vmid}/status/start"),
            json!(UPID),
        );
        task_ok(&f);
        // The fake flips status/current to running once the start POST lands.

        let mut row = row::load(&ctx.pool, id).await.expect("load").expect("row");
        let mut r = stopped_resource(id);
        r.status.vmid = vmid;
        r.status.power_state = VmPowerState::Stopped;

        let now = now();
        let outcome = VmProvider
            .step_start_lifecycle(&ctx, &mut r, &mut row, now)
            .await
            .expect("start");
        assert!(matches!(outcome, Outcome::Progress(step) if step.name == "start"));
        assert_eq!(r.status.power_state, VmPowerState::Running);
        assert_eq!(row.status.power_state, VmPowerState::Running);

        // Second call: already running → skipped, no new start request.
        let before = r.status.power_state;
        let outcome = VmProvider
            .step_start_lifecycle(&ctx, &mut r, &mut row, now)
            .await
            .expect("start again");
        assert!(
            matches!(outcome, Outcome::Progress(step) if step.name == "start" && step.outcome == StepOutcome::Skipped)
        );
        assert_eq!(r.status.power_state, before);
        // Only one start mutation was ever sent.
        assert_eq!(f.mutation_count(), 1);
    }

    // ---- stop ------------------------------------------------------------

    #[tokio::test]
    async fn stop_turns_running_vm_off() {
        let Some((_test, db)) = test_db().await else {
            return;
        };
        let pool = db.pool();
        let (f, addr) = FakePve::start().await;
        let pve = client_for(addr);
        let vmid = 10001u32;
        let (id, _) = seed_vm(pool).await;
        let ctx = VmCtx::new(pool.clone(), pve.clone());

        pool_member(&f, vmid);
        vm_config(&f, vmid);
        vm_status_running(&f, vmid);
        f.on(
            "POST",
            &format!("/nodes/{NODE}/qemu/{vmid}/status/stop"),
            json!(UPID),
        );
        task_ok(&f);

        let mut row = row::load(&ctx.pool, id).await.expect("load").expect("row");
        let mut r = stopped_resource(id);
        r.status.vmid = vmid;
        r.status.power_state = VmPowerState::Running;

        let now = now();
        let outcome = VmProvider
            .step_stop(&ctx, &mut r, &mut row, now)
            .await
            .expect("stop");
        assert!(matches!(outcome, Outcome::Progress(step) if step.name == "stop"));
        assert_eq!(r.status.power_state, VmPowerState::Stopped);

        // Second call: already stopped → skipped, no new stop request.
        let before = r.status.power_state;
        let outcome = VmProvider
            .step_stop(&ctx, &mut r, &mut row, now)
            .await
            .expect("stop again");
        assert!(
            matches!(outcome, Outcome::Progress(step) if step.name == "stop" && step.outcome == StepOutcome::Skipped)
        );
        assert_eq!(r.status.power_state, before);
        // Shutdown is unrouted here (refused), then the hard stop; the
        // skipped second call adds nothing.
        assert_eq!(f.mutation_count(), 2);
    }

    fn sd_upid() -> String {
        UPID.replace("qmstart", "qmshutdown")
    }

    fn st_upid() -> String {
        UPID.replace("qmstart", "qmstop")
    }

    fn task_state(f: &FakePve, upid: &str, status: Value) {
        f.on("GET", &format!("/nodes/{NODE}/tasks/{upid}/status"), status);
    }

    fn task_done() -> Value {
        json!({"status": "stopped", "exitstatus": "OK"})
    }

    fn task_running() -> Value {
        json!({"status": "running"})
    }

    fn task_error() -> Value {
        json!({"status": "stopped", "exitstatus": "ERROR: boom"})
    }

    /// A running VM ready to be stopped, with routes for both power actions.
    async fn stop_fixture(
        pool: &sqlx::PgPool,
        f: &FakePve,
        addr: SocketAddr,
        persisted: Option<String>,
    ) -> (VmCtx, Resource<VmSpec, VmStatus>, VmRow) {
        let ctx = VmCtx::new(pool.clone(), client_for(addr));
        let vmid = 10001u32;
        let (id, _) = seed_vm(pool).await;
        pool_member(f, vmid);
        vm_config(f, vmid);
        vm_status_running(f, vmid);
        f.on(
            "POST",
            &format!("/nodes/{NODE}/qemu/{vmid}/status/shutdown"),
            json!(sd_upid()),
        );
        f.on(
            "POST",
            &format!("/nodes/{NODE}/qemu/{vmid}/status/stop"),
            json!(st_upid()),
        );
        if let Some(u) = &persisted {
            row::set_task_upid(pool, id, Some(u))
                .await
                .expect("persist");
        }
        let row = row::load(&ctx.pool, id).await.expect("load").expect("row");
        let mut r = stopped_resource(id);
        r.status.vmid = vmid;
        r.status.power_state = VmPowerState::Running;
        (ctx, r, row)
    }

    fn hits(f: &FakePve, what: &str) -> usize {
        f.mutations()
            .iter()
            .filter(|q| q.path.ends_with(what))
            .count()
    }

    fn is_wait(o: &Outcome) -> bool {
        matches!(o, Outcome::Wait(..))
    }

    #[tokio::test]
    async fn stop_prefers_graceful_shutdown() {
        let Some((_test, db)) = test_db().await else {
            return;
        };
        let (f, addr) = FakePve::start().await;
        let (ctx, mut r, mut row) = stop_fixture(db.pool(), &f, addr, None).await;
        task_state(&f, &sd_upid(), task_done());
        VmProvider
            .step_stop(&ctx, &mut r, &mut row, now())
            .await
            .expect("stop");
        assert_eq!(r.status.power_state, VmPowerState::Stopped);
        assert_eq!(hits(&f, "/status/shutdown"), 1);
        assert_eq!(hits(&f, "/status/stop"), 0, "no hard stop when ACPI worked");
        // Twice: Proxmox reports stopped, so a skipped step, no new requests.
        let again = VmProvider
            .step_stop(&ctx, &mut r, &mut row, now())
            .await
            .expect("again");
        assert!(matches!(again, Outcome::Progress(s) if s.outcome == StepOutcome::Skipped));
        assert_eq!(f.mutation_count(), 1);
    }

    #[tokio::test]
    async fn failed_shutdown_checkpoints_a_hard_stop_and_returns_without_waiting() {
        let Some((_test, db)) = test_db().await else {
            return;
        };
        let (f, addr) = FakePve::start().await;
        f.hold_shutdown();
        let (ctx, mut r, mut row) = stop_fixture(db.pool(), &f, addr, None).await;
        task_state(&f, &sd_upid(), task_error());
        task_state(&f, &st_upid(), task_done());
        let out = VmProvider
            .step_stop(&ctx, &mut r, &mut row, now())
            .await
            .expect("stop");
        assert!(is_wait(&out), "the hard stop is awaited by the next call");
        assert_eq!(
            row.status.pve_task_upid.as_deref(),
            Some(st_upid().as_str())
        );
        assert_eq!(hits(&f, "/status/shutdown"), 1);
        assert_eq!(hits(&f, "/status/stop"), 1);
        // Next call: the persisted qmstop finishes and the VM is recorded stopped.
        let out = VmProvider
            .step_stop(&ctx, &mut r, &mut row, now())
            .await
            .expect("resume");
        assert!(matches!(out, Outcome::Progress(_)));
        assert_eq!(r.status.power_state, VmPowerState::Stopped);
        assert!(row.status.pve_task_upid.is_none());
        assert_eq!(f.mutation_count(), 2, "no new requests on resume");
    }

    #[tokio::test]
    async fn timed_out_shutdown_falls_back_to_hard_stop() {
        let Some((_test, db)) = test_db().await else {
            return;
        };
        let (f, addr) = FakePve::start().await;
        f.hold_shutdown();
        let (ctx, mut r, mut row) = stop_fixture(db.pool(), &f, addr, None).await;
        task_state(&f, &sd_upid(), task_running());
        let out = VmProvider
            .step_stop(&ctx, &mut r, &mut row, now())
            .await
            .expect("stop");
        assert!(is_wait(&out));
        assert_eq!(
            row.status.pve_task_upid.as_deref(),
            Some(st_upid().as_str())
        );
        assert_eq!(hits(&f, "/status/stop"), 1);
    }

    #[tokio::test]
    async fn persisted_shutdown_still_running_falls_back_after_the_wait() {
        let Some((_test, db)) = test_db().await else {
            return;
        };
        let (f, addr) = FakePve::start().await;
        f.hold_shutdown();
        let (ctx, mut r, mut row) = stop_fixture(db.pool(), &f, addr, Some(sd_upid())).await;
        task_state(&f, &sd_upid(), task_running());
        task_state(&f, &st_upid(), task_done());
        let out = VmProvider
            .step_stop(&ctx, &mut r, &mut row, now())
            .await
            .expect("stop");
        // A timed-out persisted shutdown means hard stop, no second ACPI request.
        assert!(is_wait(&out));
        assert_eq!(hits(&f, "/status/shutdown"), 0);
        assert_eq!(hits(&f, "/status/stop"), 1);
        assert_eq!(
            row.status.pve_task_upid.as_deref(),
            Some(st_upid().as_str())
        );
    }

    #[tokio::test]
    async fn persisted_shutdown_that_succeeded_is_recorded_stopped() {
        let Some((_test, db)) = test_db().await else {
            return;
        };
        let (f, addr) = FakePve::start().await;
        let (ctx, mut r, mut row) = stop_fixture(db.pool(), &f, addr, Some(sd_upid())).await;
        task_state(&f, &sd_upid(), task_done());
        // The guest is off by now.
        vm_config(&f, 10001);
        let out = VmProvider
            .step_stop(&ctx, &mut r, &mut row, now())
            .await
            .expect("stop");
        assert!(matches!(out, Outcome::Progress(_)));
        assert_eq!(r.status.power_state, VmPowerState::Stopped);
        assert_eq!(f.mutation_count(), 0);
    }

    #[tokio::test]
    async fn persisted_stop_still_running_waits() {
        let Some((_test, db)) = test_db().await else {
            return;
        };
        let (f, addr) = FakePve::start().await;
        let (ctx, mut r, mut row) = stop_fixture(db.pool(), &f, addr, Some(st_upid())).await;
        task_state(&f, &st_upid(), task_running());
        let out = VmProvider
            .step_stop(&ctx, &mut r, &mut row, now())
            .await
            .expect("stop");
        assert!(is_wait(&out));
        assert_eq!(f.mutation_count(), 0);
        assert_eq!(
            row.status.pve_task_upid.as_deref(),
            Some(st_upid().as_str())
        );
    }

    #[tokio::test]
    async fn failed_stop_task_is_cleared_so_the_retry_reissues_it() {
        let Some((_test, db)) = test_db().await else {
            return;
        };
        let (f, addr) = FakePve::start().await;
        f.hold_shutdown();
        let (ctx, mut r, mut row) = stop_fixture(db.pool(), &f, addr, Some(st_upid())).await;
        task_state(&f, &st_upid(), task_error());
        let out = VmProvider.step_stop(&ctx, &mut r, &mut row, now()).await;
        assert!(out.is_err());
        assert!(row.status.pve_task_upid.is_none(), "cleared in the row");
        let persisted = row::load(&ctx.pool, r.id.as_uuid())
            .await
            .expect("load")
            .expect("row");
        assert!(
            persisted.status.pve_task_upid.is_none(),
            "cleared in the db"
        );
        // Retry: not stuck on the dead task; the stop is asked for again.
        task_state(&f, &st_upid(), task_done());
        f.on_status(
            "POST",
            &format!("/nodes/{NODE}/qemu/10001/status/shutdown"),
            500,
            json!({"errors": "boom"}),
        );
        let mut row = persisted;
        VmProvider
            .step_stop(&ctx, &mut r, &mut row, now())
            .await
            .expect("retry");
        assert_eq!(hits(&f, "/status/stop"), 1, "reissued");
        assert_eq!(r.status.power_state, VmPowerState::Stopped);
    }

    #[tokio::test]
    async fn shutdown_request_error_falls_back_to_stop() {
        let Some((_test, db)) = test_db().await else {
            return;
        };
        let (f, addr) = FakePve::start().await;
        let (ctx, mut r, mut row) = stop_fixture(db.pool(), &f, addr, None).await;
        f.on_status(
            "POST",
            &format!("/nodes/{NODE}/qemu/10001/status/shutdown"),
            500,
            json!({"errors": "boom"}),
        );
        task_state(&f, &st_upid(), task_done());
        let out = VmProvider
            .step_stop(&ctx, &mut r, &mut row, now())
            .await
            .expect("stop");
        assert!(matches!(out, Outcome::Progress(_)));
        assert_eq!(r.status.power_state, VmPowerState::Stopped);
        assert_eq!(hits(&f, "/status/stop"), 1);
    }

    #[tokio::test]
    async fn step_power_resumes_a_persisted_shutdown_task() {
        let Some((_test, db)) = test_db().await else {
            return;
        };
        let (f, addr) = FakePve::start().await;
        let (ctx, mut r, mut row) = stop_fixture(db.pool(), &f, addr, Some(sd_upid())).await;
        r.spec.desired_power = DesiredPower::Running;
        task_state(&f, &sd_upid(), task_done());
        vm_config(&f, 10001);
        let out = VmProvider
            .step_power(&ctx, &mut r, &mut row, now())
            .await
            .expect("power");
        assert!(matches!(out, Outcome::Progress(s) if s.name == "stop"));
        assert_eq!(f.mutation_count(), 0, "resumed, not restarted");
    }

    // ---- restart ---------------------------------------------------------

    #[tokio::test]
    async fn restart_stops_then_starts() {
        let Some((_test, db)) = test_db().await else {
            return;
        };
        let pool = db.pool();
        let (f, addr) = FakePve::start().await;
        let pve = client_for(addr);
        let vmid = 10001u32;
        let (id, _) = seed_vm(pool).await;
        let ctx = VmCtx::new(pool.clone(), pve.clone());

        pool_member(&f, vmid);
        vm_config(&f, vmid);
        vm_status_running(&f, vmid);
        f.on(
            "POST",
            &format!("/nodes/{NODE}/qemu/{vmid}/status/stop"),
            json!(UPID),
        );
        task_ok(&f);
        // The fake flips status/current as the power POSTs land.
        f.on(
            "POST",
            &format!("/nodes/{NODE}/qemu/{vmid}/status/start"),
            json!(UPID),
        );
        task_ok(&f);

        let mut row = row::load(&ctx.pool, id).await.expect("load").expect("row");
        let mut r = stopped_resource(id);
        r.status.vmid = vmid;
        row.status.power_state = VmPowerState::Running;
        r.status.power_state = VmPowerState::Running;
        r.spec.desired_power = DesiredPower::Restarting;

        let now = now();
        // First pass: restarting + running → stop.
        let o1 = VmProvider
            .step_power(&ctx, &mut r, &mut row, now)
            .await
            .expect("restart pass 1");
        assert!(matches!(o1, Outcome::Progress(step) if step.name == "stop"));
        assert_eq!(r.status.power_state, VmPowerState::Stopped);
        // desired_power still Restarting (stop hasn't finished observing).
        assert_eq!(r.spec.desired_power, DesiredPower::Restarting);

        // Second pass: restarting + stopped → start, desired resets to Running.
        let o2 = VmProvider
            .step_power(&ctx, &mut r, &mut row, now)
            .await
            .expect("restart pass 2");
        assert!(matches!(o2, Outcome::Progress(step) if step.name == "start"));
        assert_eq!(r.status.power_state, VmPowerState::Running);
        assert_eq!(r.spec.desired_power, DesiredPower::Running);

        // Stop and start each sent exactly one mutation.
        let stops = f
            .mutations()
            .iter()
            .filter(|r| r.path.contains("/status/stop"))
            .count();
        let starts = f
            .mutations()
            .iter()
            .filter(|r| r.path.contains("/status/start"))
            .count();
        assert_eq!(stops, 1);
        assert_eq!(starts, 1);
    }

    // ---- power state sync ------------------------------------------------

    #[tokio::test]
    async fn sync_power_state_updates_power_and_uptime() {
        let Some((_test, db)) = test_db().await else {
            return;
        };
        let pool = db.pool();
        let (f, addr) = FakePve::start().await;
        let pve = client_for(addr);
        let vmid = 10001u32;
        let (id, _) = seed_vm(pool).await;
        let ctx = VmCtx::new(pool.clone(), pve.clone());

        pool_member(&f, vmid);
        vm_config(&f, vmid);
        vm_status_running(&f, vmid); // includes uptime: 100

        let mut row = row::load(&ctx.pool, id).await.expect("load").expect("row");
        let mut r = stopped_resource(id);
        r.status.vmid = vmid;
        r.status.power_state = VmPowerState::Stopped;

        let status = crate::sync_power_state(&ctx, &mut r, &mut row)
            .await
            .expect("sync")
            .expect("vm present");
        assert_eq!(status.power(), PowerState::Running);
        assert_eq!(r.status.power_state, VmPowerState::Running);
        assert_eq!(row.status.power_state, VmPowerState::Running);
        // Uptime comes from status/current (100 seconds in vm_status_running)
        assert_eq!(r.status.uptime, Some(100.0));
    }

    #[tokio::test]
    async fn sync_power_state_missing_vm_becomes_stopped() {
        let Some((_test, db)) = test_db().await else {
            return;
        };
        let pool = db.pool();
        let (f, addr) = FakePve::start().await;
        let pve = client_for(addr);
        let vmid = 10001u32;
        let (id, _) = seed_vm(pool).await;
        let ctx = VmCtx::new(pool.clone(), pve.clone());

        // VM is in the DB but not in Proxmox: find_vm returns None.
        f.on("GET", "/pools/nephos", json!({"members": []}));

        let mut row = row::load(&ctx.pool, id).await.expect("load").expect("row");
        row.status.power_state = VmPowerState::Running;
        let mut r = stopped_resource(id);
        r.status.vmid = vmid;
        r.status.power_state = VmPowerState::Running;

        let status = crate::sync_power_state(&ctx, &mut r, &mut row)
            .await
            .expect("sync");
        assert!(status.is_none());
        assert_eq!(r.status.power_state, VmPowerState::Stopped);
    }

    // ---- delete ----------------------------------------------------------

    #[tokio::test]
    async fn delete_releases_vmid_and_address_and_is_idempotent() {
        let Some((_test, db)) = test_db().await else {
            return;
        };
        let pool = db.pool();
        let (f, addr) = FakePve::start().await;
        let pve = client_for(addr);
        let vmid = 10001u32;
        let (id, _) = seed_vm(pool).await;
        let ctx = VmCtx::new(pool.clone(), pve.clone());

        pool_member(&f, vmid);
        vm_config(&f, vmid);
        vm_status_running(&f, vmid);
        f.on(
            "POST",
            &format!("/nodes/{NODE}/qemu/{vmid}/status/stop"),
            json!(UPID),
        );
        task_ok(&f);
        f.on("DELETE", &format!("/nodes/{NODE}/qemu/{vmid}"), json!(UPID));
        task_ok(&f);

        // Address held by this VM.
        let held: bool =
            sqlx::query_scalar("select private_ip is not null from virtual_machines where id = $1")
                .bind(id)
                .fetch_one(pool)
                .await
                .expect("read private_ip");
        assert!(held);

        VmProvider.delete_inner(&ctx, id).await.expect("delete");

        // VM gone from Proxmox, row removed, VMID and address released.
        let gone: bool =
            sqlx::query_scalar("select exists(select 1 from virtual_machines where id = $1)")
                .bind(id)
                .fetch_one(pool)
                .await
                .expect("read vm row");
        assert!(!gone, "virtual_machines row removed");
        let vmid_held: (i64,) = sqlx::query_as("select count(*) from vmids where vmid = 10001")
            .fetch_one(pool)
            .await
            .expect("read vmids");
        assert_eq!(vmid_held.0, 0, "VMID released");

        // Idempotent: second delete is a no-op, no new Proxmox mutations.
        let before_mutations = f.mutation_count();
        VmProvider
            .delete_inner(&ctx, id)
            .await
            .expect("delete again");
        assert_eq!(
            f.mutation_count(),
            before_mutations,
            "second delete sends nothing"
        );
    }

    #[tokio::test]
    async fn delete_keeps_data_volumes_unless_delete_with_vm() {
        let Some((_test, db)) = test_db().await else {
            return;
        };
        let pool = db.pool();
        let (f, addr) = FakePve::start().await;
        let pve = client_for(addr);
        let vmid = 10001u32;
        let (id, _) = seed_vm(pool).await;
        let ctx = VmCtx::new(pool.clone(), pve.clone());

        let storage_class_id: Uuid = sqlx::query_scalar("select id from storage_classes limit 1")
            .fetch_one(pool)
            .await
            .expect("storage class");

        let project_id: Uuid = sqlx::query_scalar("select project_id from resources limit 1")
            .fetch_one(pool)
            .await
            .expect("project");
        let vol_keep = Uuid::now_v7();
        let vol_drop = Uuid::now_v7();
        sqlx::query("insert into resources (id, project_id, kind, name) values ($1, $2, 'volume', 'vol-keep')")
            .bind(vol_keep).bind(project_id).execute(pool).await.expect("vol keep resource");
        sqlx::query("insert into resources (id, project_id, kind, name) values ($1, $2, 'volume', 'vol-drop')")
            .bind(vol_drop).bind(project_id).execute(pool).await.expect("vol drop resource");
        sqlx::query("insert into volumes (id, kind, size_gib, storage_class_id, vm_id, scsi_slot, serial, delete_with_vm) values ($1, 'volume', 10, $2, $3, 1, 'sn-keep', false)")
            .bind(vol_keep).bind(storage_class_id).bind(id).execute(pool).await.expect("vol keep");
        sqlx::query("insert into volumes (id, kind, size_gib, storage_class_id, vm_id, scsi_slot, serial, delete_with_vm) values ($1, 'volume', 10, $2, $3, 2, 'sn-drop', true)")
            .bind(vol_drop).bind(storage_class_id).bind(id).execute(pool).await.expect("vol drop");

        pool_member(&f, vmid);
        vm_config(&f, vmid);
        f.on("DELETE", &format!("/nodes/{NODE}/qemu/{vmid}"), json!(UPID));
        task_ok(&f);

        VmProvider.delete_inner(&ctx, id).await.expect("delete");

        // Kept volume survives with vm_id nulled.
        let keep_vm_id: Option<Uuid> =
            sqlx::query_scalar("select vm_id from volumes where id = $1")
                .bind(vol_keep)
                .fetch_one(pool)
                .await
                .expect("read kept volume");
        assert_eq!(keep_vm_id, None, "kept volume detached (vm_id null)");
        let keep_exists: bool =
            sqlx::query_scalar("select exists(select 1 from volumes where id = $1)")
                .bind(vol_keep)
                .fetch_one(pool)
                .await
                .expect("read kept volume exists");
        assert!(keep_exists, "kept volume not removed");

        // delete_with_vm volume is removed.
        let drop_exists: bool =
            sqlx::query_scalar("select exists(select 1 from volumes where id = $1)")
                .bind(vol_drop)
                .fetch_one(pool)
                .await
                .expect("read drop volume exists");
        assert!(!drop_exists, "delete_with_vm volume removed");
    }

    #[tokio::test]
    async fn delete_from_never_cloned_vm_is_a_noop() {
        let Some((_test, db)) = test_db().await else {
            return;
        };
        let pool = db.pool();
        let (f, addr) = FakePve::start().await;
        let pve = client_for(addr);
        let (id, _) = seed_vm(pool).await;
        let ctx = VmCtx::new(pool.clone(), pve.clone());

        // VM never existed in Proxmox: pool has no such member → find_vm returns None.
        f.on("GET", "/pools/nephos", json!({"members": []}));

        VmProvider
            .delete_inner(&ctx, id)
            .await
            .expect("delete never-cloned");
        // No Proxmox mutations (nothing to stop or delete).
        assert_eq!(f.mutation_count(), 0);
        // But the row/VMID/address are still cleaned up.
        let gone: bool =
            sqlx::query_scalar("select exists(select 1 from virtual_machines where id = $1)")
                .bind(id)
                .fetch_one(pool)
                .await
                .expect("read vm row");
        assert!(!gone);
    }

    #[tokio::test]
    async fn desired_power_running_starts_stopped_vm() {
        let Some((_test, db)) = test_db().await else {
            return;
        };
        let pool = db.pool();
        let (f, addr) = FakePve::start().await;
        let pve = client_for(addr);
        let vmid = 10001u32;
        let (id, _) = seed_vm(pool).await;
        let ctx = VmCtx::new(pool.clone(), pve.clone());

        pool_member(&f, vmid);
        vm_config(&f, vmid);
        f.on(
            "POST",
            &format!("/nodes/{NODE}/qemu/{vmid}/status/start"),
            json!(UPID),
        );
        task_ok(&f);
        vm_status_running(&f, vmid);

        let mut row = row::load(&ctx.pool, id).await.expect("load").expect("row");
        row.status.power_state = VmPowerState::Stopped;
        let mut r = stopped_resource(id);
        r.status.vmid = vmid;
        r.status.power_state = VmPowerState::Stopped;
        r.spec.desired_power = DesiredPower::Running;

        let now = now();
        let o = VmProvider
            .step_power(&ctx, &mut r, &mut row, now)
            .await
            .expect("power running→start");
        assert!(matches!(o, Outcome::Progress(step) if step.name == "start"));
        assert_eq!(r.status.power_state, VmPowerState::Running);
    }

    // ---- review fixes ------------------------------------------------------

    async fn db_power(pool: &sqlx::PgPool, id: Uuid) -> (String, String) {
        sqlx::query_as(
            "select power_state::text, desired_power from virtual_machines where id = $1",
        )
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("read power")
    }

    /// One reconcile pass as `reconcile_inner` does it: re-read the row, sync
    /// from Proxmox, run the power step.
    async fn power_pass(ctx: &VmCtx, id: Uuid, r: &mut Resource<VmSpec, VmStatus>) -> Outcome {
        let mut row = row::load(&ctx.pool, id).await.expect("load").expect("row");
        r.spec = row.spec.clone();
        r.status = row.status.clone();
        crate::sync_power_state(ctx, r, &mut row)
            .await
            .expect("sync");
        VmProvider
            .step_power(ctx, r, &mut row, now())
            .await
            .expect("power pass")
    }

    #[tokio::test]
    async fn restart_runs_once_across_reconcile_passes() {
        let Some((_test, db)) = test_db().await else {
            return;
        };
        let pool = db.pool();
        let (f, addr) = FakePve::start().await;
        let ctx = VmCtx::new(pool.clone(), client_for(addr));
        let vmid = 10001u32;
        let (id, _) = seed_vm(pool).await;
        sqlx::query("update virtual_machines set power_state = 'running', desired_power = 'restarting' where id = $1")
            .bind(id)
            .execute(pool)
            .await
            .expect("request restart");
        pool_member(&f, vmid);
        vm_config(&f, vmid);
        vm_status_running(&f, vmid);
        for action in ["stop", "start"] {
            f.on(
                "POST",
                &format!("/nodes/{NODE}/qemu/{vmid}/status/{action}"),
                json!(UPID),
            );
        }
        task_ok(&f);

        let mut r = stopped_resource(id);
        for _ in 0..5 {
            power_pass(&ctx, id, &mut r).await;
        }
        let count = |what: &str| {
            f.mutations()
                .iter()
                .filter(|m| m.path.contains(what))
                .count()
        };
        assert_eq!(count("/status/stop"), 1, "one stop");
        assert_eq!(count("/status/start"), 1, "one start");
        assert_eq!(
            db_power(pool, id).await,
            ("running".to_owned(), "running".to_owned()),
            "desired_power is persisted back to running"
        );
    }

    #[tokio::test]
    async fn stop_failure_does_not_record_stopped() {
        let Some((_test, db)) = test_db().await else {
            return;
        };
        let pool = db.pool();
        let (f, addr) = FakePve::start().await;
        let ctx = VmCtx::new(pool.clone(), client_for(addr));
        let vmid = 10001u32;
        let (id, _) = seed_vm(pool).await;
        sqlx::query("update virtual_machines set power_state = 'running' where id = $1")
            .bind(id)
            .execute(pool)
            .await
            .expect("running");
        pool_member(&f, vmid);
        vm_config(&f, vmid);
        vm_status_running(&f, vmid);
        f.on(
            "POST",
            &format!("/nodes/{NODE}/qemu/{vmid}/status/stop"),
            json!(UPID),
        );
        f.on(
            "GET",
            &format!("/nodes/{NODE}/tasks/{UPID}/status"),
            json!({"status": "stopped", "exitstatus": "ERROR: boom"}),
        );
        let mut row = row::load(&ctx.pool, id).await.expect("load").expect("row");
        let mut r = stopped_resource(id);
        r.status.power_state = VmPowerState::Running;
        let out = VmProvider.step_stop(&ctx, &mut r, &mut row, now()).await;
        assert!(out.is_err(), "the failed task is an error");
        assert_eq!(
            db_power(pool, id).await.0,
            "running",
            "not recorded stopped"
        );
    }

    #[tokio::test]
    async fn stopped_vm_has_no_uptime() {
        let Some((_test, db)) = test_db().await else {
            return;
        };
        let pool = db.pool();
        let (f, addr) = FakePve::start().await;
        let ctx = VmCtx::new(pool.clone(), client_for(addr));
        let vmid = 10001u32;
        let (id, _) = seed_vm(pool).await;
        pool_member(&f, vmid);
        vm_config(&f, vmid); // stopped (includes uptime: null)
        let mut row = row::load(&ctx.pool, id).await.expect("load").expect("row");
        let mut r = stopped_resource(id);
        r.status.uptime = Some(500.0);
        row.status.uptime = Some(500.0);
        crate::sync_power_state(&ctx, &mut r, &mut row)
            .await
            .expect("sync");
        assert_eq!(r.status.uptime, None);
        assert_eq!(row.status.uptime, None);
    }

    #[tokio::test]
    async fn create_flow_is_not_short_circuited_by_the_power_steps() {
        use nephos_core::condition::ConditionType;
        let Some((_test, db)) = test_db().await else {
            return;
        };
        let pool = db.pool();
        let (f, addr) = FakePve::start().await;
        let ctx = VmCtx::new(pool.clone(), client_for(addr));
        let vmid = 10001u32;
        let (id, _) = seed_vm(pool).await;
        pool_member(&f, vmid);
        vm_config(&f, vmid); // stopped
        f.on(
            "POST",
            &format!("/nodes/{NODE}/qemu/{vmid}/status/start"),
            json!(UPID),
        );
        task_ok(&f);
        let mut r = stopped_resource(id);
        let ready = |r: &Resource<VmSpec, VmStatus>| {
            r.condition(&ConditionType::Ready)
                .is_some_and(|c| c.status == nephos_core::condition::ConditionStatus::True)
        };

        // Not ready yet, VM stopped: the create flow's `start` runs (seq 4,
        // power `booting` then recorded by the ready step), not the power step.
        let mut row = row::load(&ctx.pool, id).await.expect("load").expect("row");
        let status = ctx.pve.vm_status(vmid).await.expect("status");
        let out = VmProvider
            .step_after_configured(&ctx, &mut r, &mut row, now(), &status)
            .await
            .expect("start");
        assert!(matches!(out, Outcome::Progress(s) if s.name == "start" && s.seq == 4));
        assert!(!ready(&r));

        // Running, but the guest agent does not answer: wait, not Ready.
        let mut row = row::load(&ctx.pool, id).await.expect("load").expect("row");
        let status = ctx.pve.vm_status(vmid).await.expect("status");
        assert_eq!(status.power(), PowerState::Running);
        let out = VmProvider
            .step_after_configured(&ctx, &mut r, &mut row, now(), &status)
            .await
            .expect("ready wait");
        assert!(matches!(out, Outcome::Wait(..)), "waits for the agent");
        assert!(!ready(&r));
        assert_ne!(r.phase, Phase::Ready);

        // The agent reports the reserved address: Ready.
        f.on(
            "POST",
            &format!("/nodes/{NODE}/qemu/{vmid}/agent/ping"),
            json!(null),
        );
        f.on(
            "GET",
            &format!("/nodes/{NODE}/qemu/{vmid}/agent/network-get-interfaces"),
            json!({"result": [{"name": "eth0", "ip-addresses": [
                {"ip-address": "172.16.5.2", "ip-address-type": "ipv4", "prefix": 24}
            ]}]}),
        );
        let mut row = row::load(&ctx.pool, id).await.expect("load").expect("row");
        let out = VmProvider
            .step_after_configured(&ctx, &mut r, &mut row, now(), &status)
            .await
            .expect("ready");
        assert!(matches!(out, Outcome::Done), "{out:?}");
        assert!(ready(&r));
        assert_eq!(r.phase, Phase::Ready);

        // Once Ready, the power steps take over (VM is running and wanted so).
        let out = VmProvider
            .step_after_configured(&ctx, &mut r, &mut row, now(), &status)
            .await
            .expect("power");
        assert!(matches!(out, Outcome::Done));
    }

    /// A kept and a `delete_with_vm` data volume attached to the VM, each
    /// with its `resources` row. Returns `(kept, doomed)`.
    async fn seed_volumes(pool: &sqlx::PgPool, vm: Uuid) -> (Uuid, Uuid) {
        let class: Uuid = sqlx::query_scalar("select id from storage_classes limit 1")
            .fetch_one(pool)
            .await
            .expect("class");
        let project: Uuid = sqlx::query_scalar("select project_id from resources limit 1")
            .fetch_one(pool)
            .await
            .expect("project");
        let mut ids = Vec::new();
        for (slot, name, with_vm) in [(1i16, "keep", false), (2, "drop", true)] {
            let v = Uuid::now_v7();
            sqlx::query(
                "insert into resources (id, project_id, kind, name) values ($1, $2, 'volume', $3)",
            )
            .bind(v)
            .bind(project)
            .bind(format!("vol-{name}"))
            .execute(pool)
            .await
            .expect("volume resource");
            sqlx::query("insert into volumes (id, kind, size_gib, storage_class_id, vm_id, scsi_slot, serial, delete_with_vm) values ($1, 'volume', 10, $2, $3, $4, $5, $6)")
                .bind(v)
                .bind(class)
                .bind(vm)
                .bind(slot)
                .bind(format!("sn-{name}"))
                .bind(with_vm)
                .execute(pool)
                .await
                .expect("volume");
            ids.push(v);
        }
        (ids[0], ids[1])
    }

    async fn count(pool: &sqlx::PgPool, sql: &'static str, id: Uuid) -> i64 {
        sqlx::query_scalar(sql)
            .bind(id)
            .fetch_one(pool)
            .await
            .expect("count")
    }

    #[tokio::test]
    async fn delete_retry_after_a_failure_leaks_nothing() {
        let Some((_test, db)) = test_db().await else {
            return;
        };
        let pool = db.pool();
        let (f, addr) = FakePve::start().await;
        let ctx = VmCtx::new(pool.clone(), client_for(addr));
        let vmid = 10001u32;
        let (id, _) = seed_vm(pool).await;
        let (keep, drop) = seed_volumes(pool, id).await;
        pool_member(&f, vmid);
        vm_config(&f, vmid);
        f.on("DELETE", &format!("/nodes/{NODE}/qemu/{vmid}"), json!(UPID));
        task_ok(&f);

        // Inject a failure on the last step of the database phase.
        sqlx::query("create function boom() returns trigger language plpgsql as $$ begin raise exception 'injected'; end $$")
            .execute(pool)
            .await
            .expect("fn");
        sqlx::query(
            "create trigger boom before delete on vmids for each row execute function boom()",
        )
        .execute(pool)
        .await
        .expect("trigger");

        let first = VmProvider.delete_inner(&ctx, id).await;
        assert!(first.is_err(), "the injected failure is propagated");
        // All or nothing: nothing was changed by the failed attempt.
        assert_eq!(
            count(
                pool,
                "select count(*) from virtual_machines where id = $1",
                id
            )
            .await,
            1
        );
        assert_eq!(
            count(pool, "select count(*) from resources where id = $1", drop).await,
            1
        );
        assert_eq!(
            count(pool, "select count(*) from volumes where vm_id = $1", id).await,
            2
        );

        sqlx::query("drop trigger boom on vmids")
            .execute(pool)
            .await
            .expect("drop trigger");
        VmProvider
            .delete_inner(&ctx, id)
            .await
            .expect("retry finishes the cleanup");

        assert_eq!(
            count(
                pool,
                "select count(*) from virtual_machines where id = $1",
                id
            )
            .await,
            0
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("select count(*) from vmids where vmid = 10001")
                .fetch_one(pool)
                .await
                .expect("count"),
            0,
            "VMID released"
        );
        assert_eq!(
            count(pool, "select count(*) from volumes where id = $1", drop).await,
            0
        );
        assert_eq!(
            count(pool, "select count(*) from resources where id = $1", drop).await,
            0,
            "no orphan resources row"
        );
        assert_eq!(
            count(pool, "select count(*) from resources where id = $1", id).await,
            1,
            "engine owns the VM resources row"
        );
        assert_eq!(
            count(pool, "select count(*) from volumes where id = $1 and vm_id is null and scsi_slot is null", keep).await,
            1,
            "kept volume survives detached"
        );
    }

    #[tokio::test]
    async fn delete_fails_closed_while_a_kept_volume_is_attached_in_proxmox() {
        let Some((_test, db)) = test_db().await else {
            return;
        };
        let pool = db.pool();
        let (f, addr) = FakePve::start().await;
        let ctx = VmCtx::new(pool.clone(), client_for(addr));
        let vmid = 10001u32;
        let (id, _) = seed_vm(pool).await;
        let (_keep, _drop) = seed_volumes(pool, id).await;
        pool_member(&f, vmid);
        f.on(
            "GET",
            &format!("/nodes/{NODE}/qemu/{vmid}/config"),
            json!({"name": "vm-10001", "cores": 2, "tags": TAG, "scsi1": "local-lvm:vm-10001-disk-1"}),
        );
        f.on("DELETE", &format!("/nodes/{NODE}/qemu/{vmid}"), json!(UPID));
        task_ok(&f);

        let out = VmProvider.delete_inner(&ctx, id).await;
        assert!(
            matches!(out, Err(Error::KeptVolumeAttached { .. })),
            "{out:?}"
        );
        assert_eq!(f.mutation_count(), 0, "nothing was sent to Proxmox");
        assert_eq!(
            count(
                pool,
                "select count(*) from virtual_machines where id = $1",
                id
            )
            .await,
            1
        );
    }

    #[tokio::test]
    async fn delete_retry_never_touches_a_vm_that_reused_the_vmid() {
        let Some((_test, db)) = test_db().await else {
            return;
        };
        let pool = db.pool();
        let (f, addr) = FakePve::start().await;
        let ctx = VmCtx::new(pool.clone(), client_for(addr));
        let vmid = 10001u32;
        let (id, _) = seed_vm(pool).await;
        pool_member(&f, vmid);
        vm_config(&f, vmid);
        f.on("DELETE", &format!("/nodes/{NODE}/qemu/{vmid}"), json!(UPID));
        task_ok(&f);
        VmProvider.delete_inner(&ctx, id).await.expect("delete");

        // The VMID is free, so a new VM gets it, in the database and in
        // Proxmox (the fake lists it again).
        sqlx::query("insert into vmids (vmid, purpose) values (10001, 'vm')")
            .execute(pool)
            .await
            .expect("new vm takes the vmid");
        pool_member(&f, vmid);
        vm_config(&f, vmid);
        let before = f.inner.lock().unwrap().log.len();

        VmProvider
            .delete_inner(&ctx, id)
            .await
            .expect("the retried delete is a no-op");
        assert_eq!(
            f.inner.lock().unwrap().log.len(),
            before,
            "no Proxmox request"
        );
        assert_eq!(f.mutation_count(), 1, "only the first delete's call");
        assert_eq!(
            sqlx::query_scalar::<_, i64>("select count(*) from vmids where vmid = 10001")
                .fetch_one(pool)
                .await
                .expect("count"),
            1,
            "the new VM keeps its VMID"
        );
    }

    /// `reconcile` end to end (through `reconcile_inner`) for a VM that is
    /// Ready and wanted stopped, while its stop task fails for good.
    #[tokio::test]
    async fn failed_power_op_on_a_ready_vm_keeps_its_address_and_vmid() {
        use nephos_core::condition::{Condition, ConditionStatus, ConditionType};
        use nephos_core::provider::Provider;
        let Some((_test, db)) = test_db().await else {
            return;
        };
        let pool = db.pool();
        let (f, addr) = FakePve::start().await;
        let ctx = VmCtx::new(pool.clone(), client_for(addr));
        let vmid = 10001u32;
        let (id, _) = seed_vm(pool).await;
        sqlx::query("update virtual_machines set power_state = 'running', desired_power = 'stopped' where id = $1")
            .bind(id)
            .execute(pool)
            .await
            .expect("running, wanted stopped");
        let mac = crate::mac::MacAddress::from_uuid(id);
        pool_member(&f, vmid);
        // A config that already matches the spec, so reconcile gets to the
        // power step.
        f.on(
            "GET",
            &format!("/nodes/{NODE}/qemu/{vmid}/config"),
            json!({
                "name": "web-1", "cores": 2, "memory": 4096, "cpu": "x86-64-v3",
                "hotplug": 1, "tags": format!("{TAG};nephos-uid-{id}"),
                "description": format!("nephos-uid-{id}"),
                "net0": format!("vnet=nxsub1,macaddr={mac}"),
            }),
        );
        f.on(
            "GET",
            &format!("/nodes/{NODE}/storage/local-lvm/content"),
            json!([]),
        );
        vm_status_running(&f, vmid);
        f.on(
            "POST",
            &format!("/nodes/{NODE}/qemu/{vmid}/status/stop"),
            json!(UPID),
        );
        f.on(
            "GET",
            &format!("/nodes/{NODE}/tasks/{UPID}/status"),
            json!({"status": "stopped", "exitstatus": "ERROR: boom"}),
        );

        let mut r = stopped_resource(id);
        let now = now();
        for ty in [
            ConditionType::Placed,
            ConditionType::Cloned,
            ConditionType::Configured,
            ConditionType::Ready,
        ] {
            r.set_condition(Condition::new(ty, ConditionStatus::True, r.generation, now));
        }
        let out = VmProvider.reconcile(&ctx, &mut r).await;
        assert!(matches!(out, Outcome::Failed(_)), "{out:?}");
        let (ip, held): (Option<String>, i64) = (
            sqlx::query_scalar("select private_ip::text from virtual_machines where id = $1")
                .bind(id)
                .fetch_one(pool)
                .await
                .expect("ip"),
            sqlx::query_scalar("select count(*) from vmids where vmid = 10001")
                .fetch_one(pool)
                .await
                .expect("vmid"),
        );
        assert_eq!(ip.as_deref(), Some("172.16.5.2/32"), "address kept");
        assert_eq!(held, 1, "VMID kept");
        let upid: Option<String> =
            sqlx::query_scalar("select pve_task_upid from virtual_machines where id = $1")
                .bind(id)
                .fetch_one(pool)
                .await
                .expect("upid");
        assert_eq!(upid, None, "the dead task is not waited on again");
    }
}
