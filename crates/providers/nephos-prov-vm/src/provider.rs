//! The reconcile state machine: `place`, `clone`, `configure`, `cloud-init`,
//! `start`, `ready` (VM-01..06).
//!
//! Every step is idempotent (ARC-03): it decides identity from the
//! `virtual_machines` row (the source of truth), marks the outside object
//! with the resource UUID, checkpoints long tasks in `pve_task_upid`, and
//! re-checks the world before doing work.

use std::time::Duration;

use ipnet::Ipv4Net;
use nephos_core::condition::{ConditionStatus, ConditionType};
use nephos_core::operation::StepOutcome;
use nephos_core::provider::{Outcome, Step, WaitReason};
use nephos_core::resource::{Phase, Resource};
use pve_client::{CloneRequest, PowerState, Upid, Vm, VmConfigUpdate};
use time::OffsetDateTime;
use tracing::debug;
use uuid::Uuid;

use crate::cloudinit::{CloudInitInput, PasswordHash, cloud_init_applied, cloud_init_update};
use crate::configure::{ConfigureInput, configure_diff};
use crate::error::{Error, Result};
use crate::row::{self, VmRow};
use crate::spec::{VmPowerState, VmSpec, VmStatus};
use crate::{VmCtx, VmProvider};
use nephos_store::devices;

mod adoption_finish;
#[cfg(test)]
mod adoption_finish_tests;
mod adoption_prepare;
#[cfg(test)]
mod adoption_prepare_tests;
pub(crate) mod adoption_spec;
pub(crate) mod firewall;

/// One GiB in bytes.
const GIB: i64 = 1 << 30;
/// How long one reconcile call may block on a Proxmox task before it
/// reschedules (the engine's job lease is 60 s).
const TASK_WAIT: Duration = Duration::from_secs(30);
/// Reschedule delay while a Proxmox task keeps running.
const TASK_WAIT_AFTER: Duration = Duration::from_secs(15);
/// Reschedule delay while the guest is still coming up.
const GUEST_POLL: Duration = Duration::from_secs(5);
/// Reschedule delay while Proxmox has not made an object visible yet.
const VISIBLE_POLL: Duration = Duration::from_secs(10);

fn wait(reason: impl Into<String>, after: Duration) -> Outcome {
    Outcome::Wait(WaitReason::new(reason.into()), after)
}

/// Whether the condition is observed true.
fn condition_true(r: &Resource<VmSpec, VmStatus>, ty: &ConditionType) -> bool {
    r.condition(ty)
        .is_some_and(|c| c.status == ConditionStatus::True)
}

/// Records the condition true, without touching a condition that is already
/// true (so the first observation — and its reason — survives retries).
fn ensure_true(
    r: &mut Resource<VmSpec, VmStatus>,
    ty: ConditionType,
    reason: Option<String>,
    now: OffsetDateTime,
) {
    if condition_true(r, &ty) {
        return;
    }
    let mut c =
        nephos_core::condition::Condition::new(ty, ConditionStatus::True, r.generation, now);
    if let Some(reason) = reason {
        c = c.with_reason(reason);
    }
    r.set_condition(c);
}

/// The UTC instant the `start` step recorded in the `Booted` reason.
fn started_at(r: &Resource<VmSpec, VmStatus>) -> Option<OffsetDateTime> {
    let reason = r.condition(&ConditionType::Booted)?.reason.as_deref()?;
    let stamp = reason.strip_prefix("started=")?;
    OffsetDateTime::parse(stamp, &time::format_description::well_known::Rfc3339).ok()
}

/// RFC 3339 text of `now` for the `started=` reason stamp. The format cannot
/// fail, but keep the call total.
fn rfc3339(now: OffsetDateTime) -> String {
    now.format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_else(|_| now.unix_timestamp().to_string())
}

/// Whether the guest is past the ready window (VM-04): measured from the
/// `Booted` condition's `started=` stamp.
fn agent_deadline_passed(
    r: &Resource<VmSpec, VmStatus>,
    now: OffsetDateTime,
    timeout: Duration,
) -> bool {
    match started_at(r) {
        Some(started) => {
            let elapsed = (now - started).whole_seconds();
            elapsed >= i64::try_from(timeout.as_secs()).unwrap_or(i64::MAX)
        }
        // No stamp (a crash before the record): give the guest a full window
        // from the next observation instead of failing it at once.
        None => false,
    }
}

/// Syncs the power state read from Proxmox into the row and the envelope.
pub(crate) fn sync_power(r: &mut Resource<VmSpec, VmStatus>, row: &mut VmRow, power: PowerState) {
    let next = match power {
        PowerState::Running => VmPowerState::Running,
        PowerState::Stopped => {
            // Keep `booting` until the ready step decides what the stopped
            // state means (still in the boot window, or broken).
            if row.status.power_state == VmPowerState::Booting {
                row.status.power_state
            } else {
                VmPowerState::Stopped
            }
        }
        PowerState::Other => row.status.power_state,
    };
    if next != row.status.power_state {
        row.status.power_state = next;
        r.status.power_state = next;
    }
}

/// Whether Proxmox made the VM visible within a short window. A racing retry
/// may have started the clone under the call that failed.
async fn wait_for_visible(ctx: &VmCtx, vmid: u32) -> Result<bool> {
    for _ in 0..3 {
        if ctx.pve.find_vm(vmid).await?.is_some() {
            return Ok(true);
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
    Ok(false)
}

/// An empty update (no keys set, no deletions).
fn update_is_empty(update: &VmConfigUpdate) -> bool {
    update == &VmConfigUpdate::new()
}

/// The current size of the boot disk, GiB, when readable.
fn disk_gib(disk: Option<&pve_client::StorageVolume>) -> Option<u64> {
    disk.and_then(|d| d.size).map(|b| b.div_ceil(1 << 30))
}

impl VmProvider {
    /// The reconcile loop body; the trait method wraps this with failure
    /// cleanup (VM-06).
    pub(crate) async fn reconcile_inner(
        &self,
        ctx: &VmCtx,
        r: &mut Resource<VmSpec, VmStatus>,
    ) -> Result<Outcome> {
        // The row is the source of truth between calls (ARC-03): re-read it
        // so a retry after a crash sees the same identity.
        let Some(mut row) = row::load(&ctx.pool, r.id.as_uuid()).await? else {
            return Err(Error::RowMissing(r.id.as_uuid()));
        };
        r.spec = row.spec.clone();
        r.status = row.status.clone();
        if row.spec.image_build_id.is_none() {
            // Image-specific placement and failure cleanup must never run for a copy.
            return Ok(Outcome::Failed(nephos_core::provider::UserError::new(
                "spec changes to adopted Virtual Machines are unavailable",
                None,
            )));
        }
        if matches!(r.phase, Phase::Pending | Phase::Updating) {
            r.phase = Phase::Provisioning;
        }
        let now = OffsetDateTime::now_utc();

        // A requested OS-disk rebuild runs before the normal steps (IMG-12).
        if let Some(outcome) = self.rebuild_gate(ctx, r, &mut row, now).await? {
            return Ok(outcome);
        }

        // Step 1: place (host + storage + MAC + address).
        if row.status.host_id.is_none() {
            return self.step_place(ctx, r, &mut row, now).await;
        }
        if row.status.private_ip.is_none() {
            // Placement committed before reservation, or rollback released it (VM-06).
            let ip = crate::gateway_bump::allocate_and_bump(&ctx.pool, row.id, row.spec.subnet_id)
                .await?;
            row.status.private_ip = Some(ip.to_string());
            r.status = row.status.clone();
        }
        ensure_true(
            r,
            ConditionType::Placed,
            row.status.host_id.map(|h| format!("host={h}")),
            now,
        );
        // Device pinning: an attached device pins the VM to its host (DEV-01/02).
        // A VM may only run on the host its attached device lives on; detach
        // releases the pin.
        self.step_device(ctx, r, &row).await?;

        // Step 2: clone the template.
        if !condition_true(r, &ConditionType::Cloned) {
            if let Some(snapshot) = row.restore_snapshot_id {
                return self
                    .step_restore_clone(ctx, r, &mut row, snapshot, now)
                    .await;
            }
            return self.step_clone(ctx, r, &mut row, now).await;
        }

        // From here on the VM exists in Proxmox; a missing read is an error,
        // never a silent recreation (architecture, "known object, gone").
        let vm = match row.restore_snapshot_id {
            Some(_) => ctx.pve.find_snapshot_clone(row.status.vmid, row.id).await?,
            None => ctx.pve.find_vm(row.status.vmid).await?,
        };
        let Some(vm) = vm else {
            return Err(Error::VmGone {
                vmid: row.status.vmid,
            });
        };
        // Sync the observed power state and uptime from Proxmox (VM-07,
        // MON-02) so they stay current on every reconcile.
        let status = crate::sync_power_state(ctx, r, &mut row)
            .await?
            .ok_or(Error::VmGone {
                vmid: row.status.vmid,
            })?;
        if let Some(lock) = &status.lock {
            return Ok(wait(
                format!("the VM is locked by Proxmox ({lock})"),
                TASK_WAIT_AFTER,
            ));
        }

        // Step 3: configure (sizes, CPU, NIC, identity, disk grow).
        if !self.configure_is_empty(ctx, &row, &vm).await? {
            return self.step_configure(ctx, r, &mut row, &vm).await;
        }

        // Step 4: cloud-init (network, SSH keys, user data).
        if !condition_true(r, &ConditionType::Configured) {
            return self.step_cloud_init(ctx, r, &mut row, &vm, now).await;
        }

        // Attach before boot and re-check on updates, including an empty list.
        if let Err(error) = firewall::reconcile(ctx, &row, r).await {
            if matches!(
                error,
                Error::SecurityGroupNotProvisioned
                    | Error::SecurityGroupRulesChanged
                    | Error::SecurityGroupCreatePending
            ) || transient(&error)
            {
                return Ok(wait(error.to_string(), GUEST_POLL));
            }
            if condition_true(r, &ConditionType::Ready) {
                // Firewall errors on an existing guest must never trigger VM cleanup.
                let (reason, hint) = user_message(&error);
                return Ok(Outcome::Failed(nephos_core::provider::UserError::new(
                    reason, hint,
                )));
            }
            return Err(error);
        }

        if row.restore_snapshot_id.is_some() && !condition_true(r, &ConditionType::Ready) {
            // The restore finishes stopped. Its new NIC and cloud-init config
            // are in place before any subsequent start operation.
            ensure_true(
                r,
                ConditionType::Ready,
                Some("snapshot restored".into()),
                now,
            );
            row::set_power(&ctx.pool, row.id, VmPowerState::Stopped).await?;
            r.status.power_state = VmPowerState::Stopped;
            r.phase = Phase::Ready;
            return Ok(Outcome::Done);
        }
        self.step_after_configured(ctx, r, &mut row, now, &status)
            .await
    }

    /// What follows a configured VM. Until the `Ready` condition is true this
    /// is the create flow: step 5 start, step 6 ready (the guest agent
    /// reports the reserved address, VM-06). Afterwards the power steps
    /// reconcile `desired_power` (VM-07). Power steps must never short-circuit
    /// the create flow, or a new VM would be Ready before it has an address.
    pub(crate) async fn step_after_configured(
        &self,
        ctx: &VmCtx,
        r: &mut Resource<VmSpec, VmStatus>,
        row: &mut VmRow,
        now: OffsetDateTime,
        status: &pve_client::VmStatus,
    ) -> Result<Outcome> {
        if condition_true(r, &ConditionType::Ready) {
            return self.step_power(ctx, r, row, now).await;
        }

        // Step 5: start.
        if status.power() != PowerState::Running {
            return self.step_start(ctx, r, row, now).await;
        }
        // The VM is already running. Record the `Booted started=` stamp now if
        // an earlier run crashed after starting Proxmox but before committing
        // the status: without it `started_at()` returns `None` and
        // `agent_deadline_passed()` stays `false`, so a guest that never
        // answers never times out (VM-04). `ensure_true` keeps an existing
        // stamp, so the deadline is never reset once recorded.
        ensure_true(
            r,
            ConditionType::Booted,
            Some(format!("started={}", rfc3339(now))),
            now,
        );

        // Step 6: ready (guest agent reports the reserved address).
        self.step_ready(ctx, r, row, now).await
    }

    /// Device pinning: an attached device pins the VM to the host it lives on
    /// (DEV-01/02). The VM may only run on that host while the device is
    /// attached; detach releases the pin. Returns an error when the VM is
    /// placed on a different host than its attached device.
    async fn step_device(
        &self,
        ctx: &VmCtx,
        r: &Resource<VmSpec, VmStatus>,
        row: &VmRow,
    ) -> Result<Outcome> {
        let Some(device) = devices::device_attached_to_vm(&ctx.pool, r.id.as_uuid()).await? else {
            return Ok(Outcome::Progress(Step {
                seq: 0,
                name: "device",
                outcome: StepOutcome::Skipped,
            }));
        };
        let pinned = device.host_id;
        if row.status.host_id == Some(pinned) {
            return Ok(Outcome::Progress(Step {
                seq: 0,
                name: "device",
                outcome: StepOutcome::Ok,
            }));
        }
        Err(Error::DevicePinsHost {
            vmid: row.status.vmid,
            host: pinned,
        })
    }
}

mod boot;
mod create;
mod errors;
mod rebuild;
pub(crate) mod restore;
mod template;
pub(crate) use errors::{retry_cleanup, transient, user_message};

#[cfg(test)]
mod device_tests;

#[cfg(test)]
mod tests;
