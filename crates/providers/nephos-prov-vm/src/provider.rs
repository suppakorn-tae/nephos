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

/// The gateway of a subnet: network address plus one (`.1`).
fn gateway_of(cidr: Ipv4Net) -> Option<std::net::Ipv4Addr> {
    let network = cidr.network();
    Some(std::net::Ipv4Addr::from(u32::from(network) + 1))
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
        if matches!(r.phase, Phase::Pending | Phase::Updating) {
            r.phase = Phase::Provisioning;
        }
        let now = OffsetDateTime::now_utc();

        // Step 1: place (host + storage + MAC + address).
        if row.status.host_id.is_none() {
            return self.step_place(ctx, r, &mut row, now).await;
        }
        if row.status.private_ip.is_none() {
            // A failed step released the address (VM-06); a retry re-reserves
            // it. allocate_vm_address returns the held address when one is.
            let ip = nephos_ipam::allocate_vm_address(&ctx.pool, r.id.as_uuid()).await?;
            row.status.private_ip = Some(ip.to_string());
            r.status = row.status.clone();
        }
        ensure_true(
            r,
            ConditionType::Placed,
            row.status.host_id.map(|h| format!("host={h}")),
            now,
        );

        // Step 2: clone the template.
        if !condition_true(r, &ConditionType::Cloned) {
            return self.step_clone(ctx, r, &mut row, now).await;
        }

        // From here on the VM exists in Proxmox; a missing read is an error,
        // never a silent recreation (architecture, "known object, gone").
        let Some(vm) = ctx.pve.find_vm(row.status.vmid).await? else {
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

    // ---- step 1: place -----------------------------------------------------

    /// Chooses the host and storage (nephos-sched), reserves the address
    /// (nephos-ipam) and marks the placement with the derived MAC.
    async fn step_place(
        &self,
        ctx: &VmCtx,
        r: &mut Resource<VmSpec, VmStatus>,
        row: &mut VmRow,
        now: OffsetDateTime,
    ) -> Result<Outcome> {
        let candidates = nephos_store::hosts::candidates(&ctx.pool).await?;
        let req = nephos_sched::Request {
            vcpu: row.spec.vcpu,
            memory_mib: i64::try_from(row.spec.memory_mib).map_err(|_| Error::BadRowValue {
                column: "memory_mib",
                value: "out of range".into(),
            })?,
            disk_bytes: i64::try_from(row.spec.boot_disk_gib).map_err(|_| Error::BadRowValue {
                column: "boot_disk_gib",
                value: "out of range".into(),
            })? * GIB,
            storage_class: row.spec.boot_storage_class_id,
            pinned_host: row.spec.pinned_host_id,
        };
        let placement =
            nephos_sched::place(&candidates, &req, nephos_sched::Thresholds::default())?;

        let mac = crate::mac::MacAddress::from_uuid(r.id.as_uuid());
        let marked = row::set_placement(
            &ctx.pool,
            r.id.as_uuid(),
            placement.host_id,
            placement.storage_id,
            &mac,
        )
        .await?;
        if !marked {
            // The placement landed between our reads (one worker per
            // resource makes this a crash echo, not a conflict): re-read.
            let Some(fresh) = row::load(&ctx.pool, r.id.as_uuid()).await? else {
                return Err(Error::RowMissing(r.id.as_uuid()));
            };
            *row = fresh;
            r.status = row.status.clone();
        }
        let ip = nephos_ipam::allocate_vm_address(&ctx.pool, r.id.as_uuid()).await?;
        row.status.host_id = Some(placement.host_id);
        row.status.boot_storage_id = Some(placement.storage_id);
        row.status.mac_address = mac.to_string();
        row.status.private_ip = Some(ip.to_string());
        r.status = row.status.clone();
        ensure_true(
            r,
            ConditionType::Placed,
            Some(format!("host={}", placement.host_id)),
            now,
        );
        debug!(
            host = %placement.host_id,
            storage = %placement.storage_id,
            %ip,
            "placed the VM"
        );
        Ok(Outcome::Progress(Step {
            seq: 0,
            name: "place",
            outcome: StepOutcome::Ok,
        }))
    }

    // ---- step 2: clone -----------------------------------------------------

    async fn step_clone(
        &self,
        ctx: &VmCtx,
        r: &mut Resource<VmSpec, VmStatus>,
        row: &mut VmRow,
        now: OffsetDateTime,
    ) -> Result<Outcome> {
        // Checkpointed task first: after a crash, wait on the same UPID
        // instead of starting another clone (ARC-03, rule 3).
        if let Some(upid) = &row.status.pve_task_upid {
            match ctx.pve.wait_task(&Upid::parse(upid)?, TASK_WAIT).await {
                Ok(()) => {}
                Err(pve_client::Error::TaskTimeout { .. }) => {
                    return Ok(wait("the clone task is still running", TASK_WAIT_AFTER));
                }
                Err(e) => return Err(Error::Pve(e)),
            }
            row::set_task_upid(&ctx.pool, r.id.as_uuid(), None).await?;
            row.status.pve_task_upid = None;
            return self.cloned(ctx, r, row, now, false).await;
        }

        // Already there? Adopt: mark and move on.
        if ctx.pve.find_vm(row.status.vmid).await?.is_some() {
            return self.cloned(ctx, r, row, now, true).await;
        }

        let Some((template_vmid, storage)) = self.template_for(ctx, row).await? else {
            return Err(Error::NoTemplate);
        };
        let node: String = sqlx::query_scalar("select pve_node from hosts where id = $1")
            .bind(row.status.host_id)
            .fetch_one(&ctx.pool)
            .await
            .map_err(|_| {
                Error::Store(nephos_store::Error::Options("host row is gone".to_owned()))
            })?;
        let req = CloneRequest {
            source_vmid: template_vmid,
            new_vmid: row.status.vmid,
            name: Some(r.name.clone()),
            target_node: Some(node),
            storage: Some(storage),
        };
        match ctx.pve.clone_vm(&req).await {
            // Nothing to do: the VM appeared between our check and the call.
            Ok(None) => self.cloned(ctx, r, row, now, true).await,
            Ok(Some(upid)) => {
                let upid = upid.to_string();
                row::set_task_upid(&ctx.pool, r.id.as_uuid(), Some(&upid)).await?;
                row.status.pve_task_upid = Some(upid.clone());
                r.status = row.status.clone();
                match ctx.pve.wait_task(&Upid::parse(&upid)?, TASK_WAIT).await {
                    Ok(()) => {
                        row::set_task_upid(&ctx.pool, r.id.as_uuid(), None).await?;
                        row.status.pve_task_upid = None;
                        self.cloned(ctx, r, row, now, false).await
                    }
                    Err(pve_client::Error::TaskTimeout { .. }) => {
                        Ok(wait("the clone task is still running", TASK_WAIT_AFTER))
                    }
                    Err(e) => Err(Error::Pve(e)),
                }
            }
            // The clone may have started anyway (a racing retry): in that
            // case the VM shows up, so wait for it before giving up.
            Err(e) => {
                if wait_for_visible(ctx, row.status.vmid).await? {
                    return self.cloned(ctx, r, row, now, true).await;
                }
                Err(Error::Pve(e))
            }
        }
    }

    /// Records the clone as done (the VM must be visible by then).
    async fn cloned(
        &self,
        ctx: &VmCtx,
        r: &mut Resource<VmSpec, VmStatus>,
        row: &mut VmRow,
        now: OffsetDateTime,
        adopted: bool,
    ) -> Result<Outcome> {
        if ctx.pve.find_vm(row.status.vmid).await?.is_none() {
            return Ok(wait("the clone is not visible yet", VISIBLE_POLL));
        }
        ensure_true(
            r,
            ConditionType::Cloned,
            Some(row.status.vmid.to_string()),
            now,
        );
        row::set_power(&ctx.pool, r.id.as_uuid(), VmPowerState::Provisioning).await?;
        row.status.power_state = VmPowerState::Provisioning;
        r.status = row.status.clone();
        Ok(Outcome::Progress(Step {
            seq: 1,
            name: "clone",
            outcome: if adopted {
                StepOutcome::Skipped
            } else {
                StepOutcome::Ok
            },
        }))
    }

    /// The template to clone: the host's cached copy of the build first (fast,
    /// local), then the NAS template. The boot disk always goes on the
    /// selected host's storage.
    async fn template_for(&self, ctx: &VmCtx, row: &VmRow) -> Result<Option<(u32, String)>> {
        let host_storage: Option<String> =
            sqlx::query_scalar("select pve_storage from host_storages where id = $1")
                .bind(row.status.boot_storage_id)
                .fetch_optional(&ctx.pool)
                .await?;
        let cached: Option<i32> = sqlx::query_scalar(
            "select template_vmid from host_image_cache where host_id = $1 and build_id = $2",
        )
        .bind(row.status.host_id)
        .bind(row.spec.image_build_id)
        .fetch_optional(&ctx.pool)
        .await?;
        if let Some(template_vmid) = cached {
            return Ok(host_storage.map(|s| (u32::try_from(template_vmid).unwrap_or(0), s)));
        }
        let nas: Option<i32> =
            sqlx::query_scalar("select template_vmid from image_builds where id = $1")
                .bind(row.spec.image_build_id)
                .fetch_optional(&ctx.pool)
                .await?;
        Ok(nas.and_then(|template_vmid| {
            host_storage.map(|s| (u32::try_from(template_vmid).unwrap_or(0), s))
        }))
    }

    // ---- step 3: configure -------------------------------------------------

    /// The config diff for the cloned VM; an empty diff means the step is
    /// done. `Err(DiskTooSmall)` when the boot disk would have to shrink.
    async fn configure_update_for(
        &self,
        ctx: &VmCtx,
        row: &VmRow,
        vm: &Vm,
    ) -> Result<VmConfigUpdate> {
        let (vnet_id, disk) = self.vnet_and_disk(ctx, row, vm).await?;
        let input = ConfigureInput {
            spec: &row.spec,
            status: &row.status,
            name: &row.name,
            uid: row.id,
            tag: ctx.pve.guard().tag(),
            vnet_id: &vnet_id,
            disk: disk.as_ref(),
            config: &vm.config,
        };
        match configure_diff(&input) {
            Some(diff) => {
                let mut update = VmConfigUpdate::new();
                for (key, value) in diff {
                    update = update.set(&key, value);
                }
                Ok(update)
            }
            None => Err(Error::DiskTooSmall(disk_gib(disk.as_ref()).unwrap_or(0))),
        }
    }

    /// Whether the cloned VM already matches the spec and the disk fits.
    async fn configure_is_empty(&self, ctx: &VmCtx, row: &VmRow, vm: &Vm) -> Result<bool> {
        Ok(update_is_empty(
            &self.configure_update_for(ctx, row, vm).await?,
        ))
    }

    async fn step_configure(
        &self,
        ctx: &VmCtx,
        r: &mut Resource<VmSpec, VmStatus>,
        row: &mut VmRow,
        vm: &Vm,
    ) -> Result<Outcome> {
        let update = self.configure_update_for(ctx, row, vm).await?;
        if update_is_empty(&update) {
            return Ok(Outcome::Progress(Step {
                seq: 2,
                name: "configure",
                outcome: StepOutcome::Skipped,
            }));
        }
        ctx.pve.set_vm_config(row.status.vmid, &update).await?;
        r.status = row.status.clone();
        Ok(Outcome::Progress(Step {
            seq: 2,
            name: "configure",
            outcome: StepOutcome::Ok,
        }))
    }

    /// The subnet VNet and the boot-disk volume of the cloned VM.
    async fn vnet_and_disk(
        &self,
        ctx: &VmCtx,
        row: &VmRow,
        vm: &Vm,
    ) -> Result<(String, Option<pve_client::StorageVolume>)> {
        let vnet_id: String = sqlx::query_scalar("select vnet_id from subnets where id = $1")
            .bind(row.spec.subnet_id)
            .fetch_one(&ctx.pool)
            .await
            .map_err(|_| Error::SubnetGone {
                subnet: row.spec.subnet_id,
            })?;
        let storage: Option<String> =
            sqlx::query_scalar("select pve_storage from host_storages where id = $1")
                .bind(row.status.boot_storage_id)
                .fetch_optional(&ctx.pool)
                .await?;
        let disk = match storage {
            Some(storage) => {
                let volumes = ctx.pve.storage_content(&vm.node, &storage, None).await?;
                let prefix = format!("{storage}:vm-{}-disk", row.status.vmid);
                volumes.into_iter().find(|v| v.volid.starts_with(&prefix))
            }
            None => None,
        };
        Ok((vnet_id, disk))
    }

    // ---- step 4: cloud-init ------------------------------------------------

    pub(crate) async fn step_cloud_init(
        &self,
        ctx: &VmCtx,
        r: &mut Resource<VmSpec, VmStatus>,
        row: &mut VmRow,
        vm: &Vm,
        now: OffsetDateTime,
    ) -> Result<Outcome> {
        let input = self.cloud_init_input(ctx, r, row).await?;
        if cloud_init_applied(&input, vm) {
            ensure_true(
                r,
                ConditionType::Configured,
                Some("cloud-init applied".to_owned()),
                now,
            );
            return Ok(Outcome::Progress(Step {
                seq: 3,
                name: "cloud-init",
                outcome: StepOutcome::Skipped,
            }));
        }
        let update = cloud_init_update(&input);
        ctx.pve.set_vm_config(row.status.vmid, &update).await?;
        ensure_true(
            r,
            ConditionType::Configured,
            Some("cloud-init applied".to_owned()),
            now,
        );
        Ok(Outcome::Progress(Step {
            seq: 3,
            name: "cloud-init",
            outcome: StepOutcome::Ok,
        }))
    }

    /// The cloud-init input: the spec, the keys from `vm_ssh_keys`, the
    /// gateway address (AD-06) and the VPC search domain (ARC-09).
    async fn cloud_init_input(
        &self,
        ctx: &VmCtx,
        r: &Resource<VmSpec, VmStatus>,
        row: &VmRow,
    ) -> Result<CloudInitInput> {
        let (vpc_id, cidr_text): (Uuid, String) =
            sqlx::query_as("select vpc_id, cidr::text from subnets where id = $1")
                .bind(row.spec.subnet_id)
                .fetch_one(&ctx.pool)
                .await
                .map_err(|_| Error::SubnetGone {
                    subnet: row.spec.subnet_id,
                })?;
        let cidr: Ipv4Net = cidr_text.parse().map_err(|_| Error::BadRowValue {
            column: "cidr",
            value: cidr_text,
        })?;
        let vpc_name: Option<String> =
            sqlx::query_scalar("select name from resources where id = $1 and kind = 'vpc'")
                .bind(vpc_id)
                .fetch_optional(&ctx.pool)
                .await?;
        let ssh_keys: Vec<String> = sqlx::query_scalar(
            "select public_key from vm_ssh_keys where vm_id = $1 order by added_at, fingerprint",
        )
        .bind(r.id.as_uuid())
        .fetch_all(&ctx.pool)
        .await?;
        let password_hash: Option<String> = sqlx::query_scalar(
            "select case when password_login then password_hash end \
                 from virtual_machines where id = $1",
        )
        .bind(r.id.as_uuid())
        .fetch_one(&ctx.pool)
        .await?;
        Ok(CloudInitInput {
            login_user: row.spec.login_user.clone(),
            ssh_keys,
            password_hash: password_hash.map(PasswordHash),
            hostname: r.name.clone(),
            nameserver: gateway_of(cidr),
            search_domain: vpc_name.map(|n| format!("{n}.internal")),
            package_upgrade: row.spec.package_upgrade,
            serial_console: row.spec.serial_console,
        })
    }

    // ---- step 5: start -----------------------------------------------------

    async fn step_start(
        &self,
        ctx: &VmCtx,
        r: &mut Resource<VmSpec, VmStatus>,
        row: &mut VmRow,
        now: OffsetDateTime,
    ) -> Result<Outcome> {
        // Checkpointed start task (a crash between the call and the record).
        if let Some(upid) = &row.status.pve_task_upid {
            match ctx.pve.wait_task(&Upid::parse(upid)?, TASK_WAIT).await {
                Ok(()) => {}
                Err(pve_client::Error::TaskTimeout { .. }) => {
                    return Ok(wait("the start task is still running", TASK_WAIT_AFTER));
                }
                Err(e) => return Err(Error::Pve(e)),
            }
            row::set_task_upid(&ctx.pool, r.id.as_uuid(), None).await?;
            row.status.pve_task_upid = None;
        }
        // Already running: nothing to do (a concurrent start won the race, or
        // a retry after a crash in the ready step).
        let status = ctx.pve.vm_status(row.status.vmid).await?;
        if status.power() == PowerState::Running {
            ensure_true(
                r,
                ConditionType::Booted,
                Some(format!("started={}", rfc3339(now))),
                now,
            );
            return Ok(Outcome::Progress(Step {
                seq: 4,
                name: "start",
                outcome: StepOutcome::Skipped,
            }));
        }
        let Some(upid) = ctx.pve.start_vm(row.status.vmid).await? else {
            // Power said not-running, start saw it running: the read was
            // stale. Loop once with a fresh read instead of recursing.
            let status = ctx.pve.vm_status(row.status.vmid).await?;
            if status.power() == PowerState::Running {
                ensure_true(
                    r,
                    ConditionType::Booted,
                    Some(format!("started={}", rfc3339(now))),
                    now,
                );
                return Ok(Outcome::Progress(Step {
                    seq: 4,
                    name: "start",
                    outcome: StepOutcome::Skipped,
                }));
            }
            return Err(Error::VmGone {
                vmid: row.status.vmid,
            });
        };
        let upid = upid.to_string();
        row::set_task_upid(&ctx.pool, r.id.as_uuid(), Some(&upid)).await?;
        row.status.pve_task_upid = Some(upid.clone());
        row::set_power(&ctx.pool, r.id.as_uuid(), VmPowerState::Booting).await?;
        row.status.power_state = VmPowerState::Booting;
        // Record the start before waiting: the ready deadline (VM-04) is
        // measured from this instant even across a crash.
        ensure_true(
            r,
            ConditionType::Booted,
            Some(format!("started={}", rfc3339(now))),
            now,
        );
        match ctx.pve.wait_task(&Upid::parse(&upid)?, TASK_WAIT).await {
            Ok(()) => {
                row::set_task_upid(&ctx.pool, r.id.as_uuid(), None).await?;
                row.status.pve_task_upid = None;
                r.status = row.status.clone();
                Ok(Outcome::Progress(Step {
                    seq: 4,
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

    // ---- step 6: ready -----------------------------------------------------

    async fn step_ready(
        &self,
        ctx: &VmCtx,
        r: &mut Resource<VmSpec, VmStatus>,
        row: &mut VmRow,
        now: OffsetDateTime,
    ) -> Result<Outcome> {
        // Sync the power state from Proxmox on the way through.
        let status = ctx.pve.vm_status(row.status.vmid).await?;
        match status.power() {
            PowerState::Running => sync_power(r, row, PowerState::Running),
            // A started VM that is stopped again is broken (VM-06).
            PowerState::Stopped => return Err(Error::StoppedDuringBoot),
            PowerState::Other => {
                return Ok(wait(format!("the VM is {}", status.status), GUEST_POLL));
            }
        }
        // The column is `inet`, read as text (`172.16.5.2/32`); the guest
        // agent reports the bare address.
        let ip = row
            .status
            .private_ip
            .as_deref()
            .and_then(|ip| ip.split('/').next())
            .map(str::to_owned)
            .ok_or(Error::IpMissing {
                vmid: row.status.vmid,
            })?;

        // Full images carry a guest agent (IMG-09): ready means the agent
        // answers and reports the reserved address. Basic images have none;
        // for them, running is ready.
        let detail = if self.build_is_basic(ctx, row).await? {
            "the power state is running".to_owned()
        } else {
            let ping = ctx.pve.agent_ping(row.status.vmid).await;
            if ping.is_err() {
                if agent_deadline_passed(r, now, ctx.ready_timeout) {
                    return Err(Error::GuestTimeout);
                }
                return Ok(wait("waiting for the guest agent", GUEST_POLL));
            }
            let interfaces = ctx.pve.agent_interfaces(row.status.vmid).await?;
            let reported = interfaces.iter().any(|iface| {
                iface
                    .ip_addresses
                    .iter()
                    .any(|a| a.address == ip && a.kind == "ipv4")
            });
            if !reported {
                if agent_deadline_passed(r, now, ctx.ready_timeout) {
                    return Err(Error::GuestTimeout);
                }
                return Ok(wait(
                    "the guest has not reported its address yet",
                    GUEST_POLL,
                ));
            }
            format!("the guest agent reports {ip}")
        };

        row::set_power(&ctx.pool, r.id.as_uuid(), VmPowerState::Running).await?;
        row.status.power_state = VmPowerState::Running;
        r.status = row.status.clone();
        r.phase = Phase::Ready;
        ensure_true(r, ConditionType::Ready, Some(detail), now);
        r.mark_observed();
        Ok(Outcome::Done)
    }

    /// Whether the build is a *Basic* image without a guest agent (IMG-09).
    async fn build_is_basic(&self, ctx: &VmCtx, row: &VmRow) -> Result<bool> {
        let kind: String =
            sqlx::query_scalar("select test_result::text from image_builds where id = $1")
                .bind(row.spec.image_build_id)
                .fetch_one(&ctx.pool)
                .await
                .map_err(|_| Error::BuildGone {
                    build: row.spec.image_build_id,
                })?;
        Ok(kind == "basic")
    }

    // ---- failure cleanup (VM-06) --------------------------------------------

    /// After a failed step: clear the task checkpoint, release the address,
    /// and delete the VM when the clone never completed (a half-clone is
    /// never useful). A completed clone is kept so the user can open the
    /// console and see what failed.
    pub(crate) async fn rollback(&self, ctx: &VmCtx, r: &Resource<VmSpec, VmStatus>) -> Result<()> {
        // Create-time cleanup only: once the VM is Ready it is live and its
        // address is in use. A failed power operation then only drops the
        // task checkpoint so a dead task is not waited on forever.
        if condition_true(r, &ConditionType::Ready) {
            return row::set_task_upid(&ctx.pool, r.id.as_uuid(), None).await;
        }
        let vmid = r.status.vmid;
        let cloned = condition_true(r, &ConditionType::Cloned);
        if !cloned && let Ok(Some(upid)) = ctx.pve.delete_vm(vmid).await {
            let _ = ctx.pve.wait_task(&upid, TASK_WAIT).await;
        }
        row::set_task_upid(&ctx.pool, r.id.as_uuid(), None).await?;
        let _ = nephos_ipam::release_vm_address(&ctx.pool, r.id.as_uuid()).await;
        Ok(())
    }
}

/// Turns a provider error into the user-facing text (UX-03).
pub(crate) fn user_message(e: &Error) -> (String, Option<String>) {
    match e {
        Error::Placement(nephos_sched::PlacementError::NoCapacity(reasons)) => {
            let detail = reasons
                .iter()
                .take(2)
                .map(|(_, why)| why.to_string())
                .collect::<Vec<_>>()
                .join("; ");
            (
                "no host has room for this virtual machine".to_owned(),
                Some(detail),
            )
        }
        Error::Ipam(nephos_ipam::Error::Exhausted(_)) => (
            "the subnet has no free addresses".to_owned(),
            Some("add another subnet or free an address".to_owned()),
        ),
        Error::Placement(nephos_sched::PlacementError::UnknownHost) => (
            "the chosen host does not exist".to_owned(),
            Some("pick another host".to_owned()),
        ),
        Error::Ipam(_) => (
            "the address allocation failed".to_owned(),
            Some("free an address or enlarge the subnet".to_owned()),
        ),
        Error::Pve(pve_client::Error::TaskFailed { exit_status, .. }) => (
            format!("the Proxmox task failed: {exit_status}"),
            Some("try again; if it keeps failing, check the tasks on the host".to_owned()),
        ),
        Error::Pve(pve_client::Error::Api { status, message }) => (
            format!("Proxmox refused the request ({status}): {message}"),
            None,
        ),
        Error::Pve(other) => (
            format!("Proxmox error: {other}"),
            Some("check the Proxmox cluster health and try again".to_owned()),
        ),
        Error::NoTemplate => (
            "no template for this image on the selected host or the NAS".to_owned(),
            Some("the image may still be downloading; try again later".to_owned()),
        ),
        Error::DiskTooSmall(current) => (
            "the boot disk cannot be smaller than the template disk".to_owned(),
            Some(format!(
                "use a disk of {current} GiB or more, or another image"
            )),
        ),
        Error::StoppedDuringBoot => (
            "the virtual machine stopped during boot".to_owned(),
            Some("open the console to see what failed".to_owned()),
        ),
        Error::GuestTimeout => (
            "the guest did not become ready in time".to_owned(),
            Some("open the console or check the image; then try again".to_owned()),
        ),
        Error::RowMissing(_)
        | Error::SubnetGone { .. }
        | Error::BuildGone { .. }
        | Error::VmGone { .. }
        | Error::IpMissing { .. } => (
            "the record of this virtual machine is incomplete".to_owned(),
            Some("ask an administrator to check Nephos".to_owned()),
        ),
        Error::Db(_) => (
            "database error while creating the virtual machine".to_owned(),
            Some("ask an administrator to check Nephos".to_owned()),
        ),
        Error::Store(_) => (
            "the host inventory is unavailable".to_owned(),
            Some("the host inventory may be stale; try again".to_owned()),
        ),
        Error::BadRowValue { column, value } => (
            format!("the VM record holds an unknown value in `{column}`: {value}"),
            Some("ask an administrator to check Nephos".to_owned()),
        ),
        Error::NoProxmoxConnection | Error::Secret(_) => (
            "the panel cannot talk to Proxmox".to_owned(),
            Some("check the Proxmox connection settings".to_owned()),
        ),
        Error::KeptVolumeAttached { .. } => (
            "a data volume is still attached to this virtual machine in Proxmox".to_owned(),
            Some("detach the volume first, deleting now would destroy its disk".to_owned()),
        ),
        Error::AgentNotReady(_) => ("the guest agent is not answering yet".to_owned(), None),
    }
}

/// Whether the error is worth a pause and retry rather than a failure.
pub(crate) fn transient(e: &Error) -> bool {
    match e {
        Error::Pve(pve_client::Error::Transport(_)) => true,
        Error::Pve(pve_client::Error::Api { status, .. }) => *status >= 500,
        Error::Store(_) | Error::AgentNotReady(_) => true,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CpuType;
    use crate::spec::DesiredPower;
    use nephos_core::condition::Condition;
    use nephos_core::ids::{ProjectId, ResourceId};
    use nephos_core::kinds::Kind;
    use time::OffsetDateTime;

    fn at(s: &str) -> OffsetDateTime {
        let format =
            time::macros::format_description!("[year]-[month]-[day]T[hour]:[minute]:[second]Z");
        let defaults = time::parsing::Parsed::new()
            .with_offset_hour(0)
            .expect("offset hour")
            .with_offset_minute_signed(0)
            .expect("offset minute");
        OffsetDateTime::parse_with_defaults(s.as_bytes(), &format, defaults).expect("time")
    }

    fn spec() -> VmSpec {
        VmSpec {
            project_id: ProjectId::new(),
            image_build_id: Uuid::now_v7(),
            subnet_id: Uuid::now_v7(),
            shape_id: None,
            vcpu: 2,
            memory_mib: 2048,
            boot_disk_gib: 20,
            boot_storage_class_id: Uuid::now_v7(),
            cpu_type: CpuType::X86_64_V3,
            cpu_limit: None,
            cpu_units: None,
            login_user: "ciuser".to_owned(),
            password_login: false,
            package_upgrade: false,
            serial_console: false,
            pinned_host_id: None,
            desired_power: DesiredPower::Running,
        }
    }

    fn status() -> VmStatus {
        VmStatus {
            vmid: 100,
            host_id: None,
            boot_storage_id: None,
            mac_address: "00:11:22:33:44:55".to_owned(),
            private_ip: None,
            power_state: VmPowerState::Provisioning,
            needs_restart: false,
            pve_task_upid: None,
            uptime: None,
        }
    }

    fn resource(status: VmStatus) -> Resource<VmSpec, VmStatus> {
        Resource::new(
            ResourceId::new(),
            ProjectId::new(),
            Kind::Vm,
            "vm-1",
            None,
            spec(),
            status,
            None,
            at("2026-12-06T08:00:00Z"),
        )
        .expect("valid resource")
    }

    #[test]
    fn started_at_is_none_without_a_booted_condition() {
        let r = resource(status());
        assert_eq!(started_at(&r), None);
    }

    #[test]
    fn started_at_parses_the_started_stamp() {
        let started = at("2026-12-06T08:00:00Z");
        let mut r = resource(status());
        r.set_condition(
            Condition::new(ConditionType::Booted, ConditionStatus::True, 1, started)
                .with_reason(format!("started={}", rfc3339(started))),
        );
        assert_eq!(started_at(&r), Some(started));
    }

    #[test]
    fn agent_deadline_passed_is_false_without_a_stamp() {
        // The bug: a crash before the step commit left no `started=` stamp, so
        // the guest never times out.
        let r = resource(status());
        let now = at("2026-12-06T08:10:00Z");
        assert!(!agent_deadline_passed(&r, now, Duration::from_secs(60)));
    }

    #[test]
    fn agent_deadline_passed_after_the_timeout() {
        let started = at("2026-12-06T08:00:00Z");
        let mut r = resource(status());
        r.set_condition(
            Condition::new(ConditionType::Booted, ConditionStatus::True, 1, started)
                .with_reason(format!("started={}", rfc3339(started))),
        );
        let now = at("2026-12-06T08:02:00Z");
        assert!(agent_deadline_passed(&r, now, Duration::from_secs(60)));
    }

    #[test]
    fn agent_deadline_passed_before_the_timeout() {
        let started = at("2026-12-06T08:00:00Z");
        let mut r = resource(status());
        r.set_condition(
            Condition::new(ConditionType::Booted, ConditionStatus::True, 1, started)
                .with_reason(format!("started={}", rfc3339(started))),
        );
        let now = at("2026-12-06T08:00:30Z");
        assert!(!agent_deadline_passed(&r, now, Duration::from_secs(60)));
    }
}
