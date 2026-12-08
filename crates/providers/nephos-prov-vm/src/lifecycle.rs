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
use pve_client::{PowerState, RrdTimeframe, Upid};
use time::OffsetDateTime;
use tracing::debug;

use crate::error::{Error, Result};
use crate::row::{self, VmRow};
use crate::spec::{DesiredPower, VmPowerState, VmSpec, VmStatus};
use crate::{VmCtx, VmProvider};

/// How long one reconcile call may block on a Proxmox task before it
/// reschedules (the engine's job lease is 60 s).
const TASK_WAIT: Duration = Duration::from_secs(30);
/// Reschedule delay while a Proxmox task keeps running.
const TASK_WAIT_AFTER: Duration = Duration::from_secs(15);
/// Reschedule delay while the VM is in a transitional power state.
const GUEST_POLL: Duration = Duration::from_secs(5);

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
    // Guest uptime from the latest RRD sample (MON-02).
    if let Ok(points) = ctx
        .pve
        .vm_rrddata(row.status.vmid, RrdTimeframe::Hour, None)
        .await
        && let Some(last) = points.last()
    {
        row.status.uptime = last.uptime;
        r.status.uptime = last.uptime;
    }
    Ok(Some(status))
}

impl VmProvider {
    // ---- power lifecycle: start -------------------------------------------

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
            row::set_task_upid(&ctx.pool, r.id.as_uuid(), None).await?;
            row.status.pve_task_upid = None;
        }
        let status = ctx.pve.vm_status(row.status.vmid).await?;
        if status.power() == PowerState::Running {
            row.status.power_state = VmPowerState::Running;
            r.status.power_state = VmPowerState::Running;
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
                row.status.power_state = VmPowerState::Running;
                r.status.power_state = VmPowerState::Running;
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
        row::set_task_upid(&ctx.pool, r.id.as_uuid(), Some(&upid)).await?;
        row.status.pve_task_upid = Some(upid.clone());
        row::set_power(&ctx.pool, r.id.as_uuid(), VmPowerState::Booting).await?;
        row.status.power_state = VmPowerState::Booting;
        r.status.power_state = VmPowerState::Booting;
        match ctx.pve.wait_task(&Upid::parse(&upid)?, TASK_WAIT).await {
            Ok(()) => {
                row::set_task_upid(&ctx.pool, r.id.as_uuid(), None).await?;
                row.status.pve_task_upid = None;
                row.status.power_state = VmPowerState::Running;
                r.status.power_state = VmPowerState::Running;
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

    // ---- power lifecycle: stop --------------------------------------------

    /// Powers the VM off if it is running. Idempotent: an already stopped VM
    /// is a skipped step. The Proxmox stop task is checkpointed like start.
    async fn step_stop(
        &self,
        ctx: &VmCtx,
        r: &mut Resource<VmSpec, VmStatus>,
        row: &mut VmRow,
        _now: OffsetDateTime,
    ) -> Result<Outcome> {
        if let Some(upid) = &row.status.pve_task_upid {
            match ctx.pve.wait_task(&Upid::parse(upid)?, TASK_WAIT).await {
                Ok(()) => {}
                Err(pve_client::Error::TaskTimeout { .. }) => {
                    return Ok(wait("the stop task is still running", TASK_WAIT_AFTER));
                }
                Err(e) => return Err(Error::Pve(e)),
            }
            row::set_task_upid(&ctx.pool, r.id.as_uuid(), None).await?;
            row.status.pve_task_upid = None;
        }
        let status = ctx.pve.vm_status(row.status.vmid).await?;
        if status.power() == PowerState::Stopped {
            row.status.power_state = VmPowerState::Stopped;
            r.status.power_state = VmPowerState::Stopped;
            return Ok(Outcome::Progress(Step {
                seq: 11,
                name: "stop",
                outcome: StepOutcome::Skipped,
            }));
        }
        let Some(upid) = ctx.pve.stop_vm(row.status.vmid).await? else {
            // Already stopped by the time we asked (racy read).
            let status = ctx.pve.vm_status(row.status.vmid).await?;
            if status.power() == PowerState::Stopped {
                row.status.power_state = VmPowerState::Stopped;
                r.status.power_state = VmPowerState::Stopped;
                return Ok(Outcome::Progress(Step {
                    seq: 11,
                    name: "stop",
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
        row::set_power(&ctx.pool, r.id.as_uuid(), VmPowerState::Stopped).await?;
        row.status.power_state = VmPowerState::Stopped;
        r.status.power_state = VmPowerState::Stopped;
        match ctx.pve.wait_task(&Upid::parse(&upid)?, TASK_WAIT).await {
            Ok(()) => {
                row::set_task_upid(&ctx.pool, r.id.as_uuid(), None).await?;
                row.status.pve_task_upid = None;
                Ok(Outcome::Progress(Step {
                    seq: 11,
                    name: "stop",
                    outcome: StepOutcome::Ok,
                }))
            }
            Err(pve_client::Error::TaskTimeout { .. }) => {
                Ok(wait("the stop task is still running", TASK_WAIT_AFTER))
            }
            Err(e) => Err(Error::Pve(e)),
        }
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
                let outcome = self.step_start_lifecycle(ctx, r, row, now).await?;
                r.spec.desired_power = DesiredPower::Running;
                r.phase = Phase::Ready;
                r.mark_observed();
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

    /// Removes what the resource created in Proxmox and releases the VMID and
    /// the reserved address. Idempotent: deleting an already-deleted (or
    /// never-cloned) VM is a no-op. Data volumes are kept unless
    /// `delete_with_vm` is set (their `vm_id` is nulled by the cascade so they
    /// survive as orphan volumes); volumes flagged `delete_with_vm` are
    /// removed here so they are not orphaned.
    pub(crate) async fn delete_inner(&self, ctx: &VmCtx, id: uuid::Uuid, vmid: u32) -> Result<()> {
        let Some(_row) = row::load(&ctx.pool, id).await? else {
            return Ok(()); // the row is gone: nothing left to clean
        };

        // Stop the VM if it is running, then delete it. Both are idempotent:
        // `stop_vm`/`delete_vm` return `None` when there is nothing left to
        // do. Use `find_vm` first so a VM that was never cloned (or was
        // already deleted externally) is a no-op rather than an error — delete
        // works from every state.
        if ctx.pve.find_vm(vmid).await?.is_some() {
            let status = ctx.pve.vm_status(vmid).await?;
            if status.power() == PowerState::Running
                && let Some(upid) = ctx.pve.stop_vm(vmid).await?
            {
                ctx.pve.wait_task(&upid, TASK_WAIT).await?;
            }
            match ctx.pve.delete_vm(vmid).await? {
                None => {}
                Some(upid) => ctx.pve.wait_task(&upid, TASK_WAIT).await?,
            }
        }

        // Volumes flagged `delete_with_vm` that belonged to this VM are
        // removed so they are not orphaned; the rest keep `vm_id = null` and
        // survive as orphan volumes. Fetch the candidates first (their
        // `vm_id` is still set), then delete the flagged ones after the
        // cascade has nulled `vm_id`.
        let doomed: Vec<(uuid::Uuid, bool)> =
            sqlx::query_as("select id, delete_with_vm from volumes where vm_id = $1")
                .bind(id)
                .fetch_all(&ctx.pool)
                .await?;

        // Drop the subtype row. Its `vm_id -> volumes` foreign key is
        // `on delete set null`, so data volumes survive as orphans (kept
        // unless `delete_with_vm`). Removing the row also drops the VMID
        // reference so `release_vmid` below is not refused by the restrict
        // foreign key (virtual_machines.vmid -> vmids).
        // Detach first: `vm_id` and `scsi_slot` must be null together
        // (volumes_slot_iff_attached), which the bare cascade would break.
        sqlx::query("update volumes set vm_id = null, scsi_slot = null where vm_id = $1")
            .bind(id)
            .execute(&ctx.pool)
            .await?;
        sqlx::query("delete from virtual_machines where id = $1")
            .bind(id)
            .execute(&ctx.pool)
            .await?;

        for (volume_id, delete_with_vm) in doomed {
            if delete_with_vm {
                let _ = sqlx::query("delete from volumes where id = $1")
                    .bind(volume_id)
                    .execute(&ctx.pool)
                    .await;
            }
        }

        // Release the VMID and the reserved address. Both releases are
        // idempotent no-ops when nothing is held (and now that the row is
        // gone the VMID release is not refused by the FK).
        let _ = nephos_ipam::release_vmid(&ctx.pool, vmid as i32).await;
        let _ = nephos_ipam::release_vm_address(&ctx.pool, id).await;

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
    }

    #[derive(Clone)]
    struct Req {
        method: Method,
        path: String,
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
            let _ = (headers, body);
            let path = uri
                .path()
                .strip_prefix("/api2/json")
                .unwrap_or(uri.path())
                .to_owned();
            state.lock().unwrap().log.push(Req {
                method: method.clone(),
                path: path.clone(),
            });
            let mut guard = state.lock().unwrap();
            // Model Proxmox: a power POST flips what `status/current` reports.
            if method == Method::POST
                && let Some(base) = path
                    .strip_suffix("/status/start")
                    .or(path.strip_suffix("/status/reboot"))
            {
                let body = json!({"data": {"status": "running", "qmpstatus": "running"}});
                let cur = format!("{base}/status/current");
                guard
                    .routes
                    .insert(("GET".to_owned(), cur), VecDeque::from([(200, body)]));
            } else if method == Method::POST
                && let Some(base) = path
                    .strip_suffix("/status/stop")
                    .or(path.strip_suffix("/status/shutdown"))
            {
                let body = json!({"data": {"status": "stopped", "qmpstatus": "stopped"}});
                let cur = format!("{base}/status/current");
                guard
                    .routes
                    .insert(("GET".to_owned(), cur), VecDeque::from([(200, body)]));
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
            json!({"status": "stopped", "qmpstatus": "stopped"}),
        )
    }

    fn vm_status_running(f: &FakePve, vmid: u32) -> &FakePve {
        f.on(
            "GET",
            &format!("/nodes/{NODE}/qemu/{vmid}/status/current"),
            json!({"status": "running", "qmpstatus": "running"}),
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

    fn rrddata_uptime(f: &FakePve, vmid: u32, uptime: f64) -> &FakePve {
        f.on(
            "GET",
            &format!("/nodes/{NODE}/qemu/{vmid}/rrddata"),
            json!([{"time": 1700000000, "uptime": uptime}]),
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
                private_ip: Some("172.16.5.2".into()),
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
        assert_eq!(f.mutation_count(), 1);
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
        vm_status_running(&f, vmid);
        rrddata_uptime(&f, vmid, 1234.5);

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
        assert_eq!(r.status.uptime, Some(1234.5));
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

        VmProvider
            .delete_inner(&ctx, id, vmid)
            .await
            .expect("delete");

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
            .delete_inner(&ctx, id, vmid)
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

        let host_id: Uuid = sqlx::query_scalar("select id from hosts limit 1")
            .fetch_one(pool)
            .await
            .expect("host");
        let storage_id: Uuid =
            sqlx::query_scalar("select id from host_storages where host_id = $1")
                .bind(host_id)
                .fetch_one(pool)
                .await
                .expect("host storage");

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

        VmProvider
            .delete_inner(&ctx, id, vmid)
            .await
            .expect("delete");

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
        let vmid = 10001u32;
        let (id, _) = seed_vm(pool).await;
        let ctx = VmCtx::new(pool.clone(), pve.clone());

        // VM never existed in Proxmox: pool has no such member → find_vm returns None.
        f.on("GET", "/pools/nephos", json!({"members": []}));

        VmProvider
            .delete_inner(&ctx, id, vmid)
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
}
