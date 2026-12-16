//! The `virtual_machines` row as the provider reads and writes it.
//!
//! The row is the source of truth between calls (ARC-03): every update is a
//! guarded, idempotent statement, so a retry after a crash sees the same
//! values and applies nothing twice.

use nephos_sched::{ClusterLimits, Placement, PlacementError, Thresholds};
use sqlx::{AssertSqlSafe, PgPool};
use uuid::Uuid;

use crate::error::{Error, Result};
use crate::mac::MacAddress;
use crate::spec::{CpuType, DesiredPower, VmPowerState, VmRebuild, VmSpec, VmStatus};
use nephos_core::ids::ProjectId;

/// One `virtual_machines` row, spec and status columns together, plus the
/// supertype fields the provider needs (name, project).
#[derive(Debug, Clone)]
pub struct VmRow {
    /// The resource UUID (`virtual_machines.id`, `resources.id`).
    pub id: Uuid,
    /// The resource name (the Proxmox `name` key and the guest hostname).
    pub name: String,
    pub spec: VmSpec,
    pub status: VmStatus,
    /// Selected source snapshot for a restored VM.
    pub restore_snapshot_id: Option<Uuid>,
    /// A requested rebuild of the OS disk (IMG-12): the request and the provider's checkpoints.
    pub rebuild: VmRebuild,
}

const SELECT: &str = "select v.id, r.name, r.project_id, v.vmid, v.subnet_id, v.host_id, \
                      v.pinned_host_id, v.image_build_id, v.shape_id, v.vcpu, v.memory_mib, \
                      v.boot_disk_gib, v.boot_storage_class_id, v.boot_storage_id, \
                      v.cpu_type::text as cpu_type, v.cpu_limit::float8 as cpu_limit, \
                      v.cpu_units, v.mac_address::text as mac_address, \
                      v.private_ip::text as private_ip, v.login_user, v.password_login, \
                      v.package_upgrade, v.serial_console, \
                      v.power_state::text as power_state, v.needs_restart, v.pve_task_upid, \
                      v.desired_power, v.restore_snapshot_id, v.backup_schedule, v.rebuild_build_id, \
                      v.rebuild_requested_at, v.rebuild_old_volid, v.rebuild_step, \
                      array(select g.security_group_id from vm_security_groups g \
                            where g.vm_id = v.id order by g.position, g.security_group_id) \
                          as security_group_ids \
                      from virtual_machines v \
                      join resources r on r.id = v.id \
                      where v.id = $1";

fn row_from(r: sqlx::postgres::PgRow) -> Result<VmRow> {
    use sqlx::Row as _;
    let id: Uuid = r.get("id");
    let vcpu = u32::try_from(r.get::<i16, _>("vcpu")).map_err(|_| Error::BadRowValue {
        column: "vcpu",
        value: "negative".into(),
    })?;
    let memory_mib =
        u64::try_from(r.get::<i32, _>("memory_mib")).map_err(|_| Error::BadRowValue {
            column: "memory_mib",
            value: "negative".into(),
        })?;
    let boot_disk_gib =
        u64::try_from(r.get::<i32, _>("boot_disk_gib")).map_err(|_| Error::BadRowValue {
            column: "boot_disk_gib",
            value: "negative".into(),
        })?;
    let vmid = u32::try_from(r.get::<i32, _>("vmid")).map_err(|_| Error::BadRowValue {
        column: "vmid",
        value: "negative".into(),
    })?;
    Ok(VmRow {
        id,
        name: r.get("name"),
        restore_snapshot_id: r.get("restore_snapshot_id"),
        rebuild: VmRebuild {
            build_id: r.get("rebuild_build_id"),
            requested_at: r.get("rebuild_requested_at"),
            old_volid: r.get("rebuild_old_volid"),
            step: r.get("rebuild_step"),
        },
        spec: VmSpec {
            project_id: ProjectId::from_uuid(r.get("project_id")),
            image_build_id: r.try_get("image_build_id")?,
            subnet_id: r.get("subnet_id"),
            shape_id: r.get("shape_id"),
            vcpu,
            memory_mib,
            boot_disk_gib,
            boot_storage_class_id: r.get("boot_storage_class_id"),
            cpu_type: CpuType::parse(&r.get::<String, _>("cpu_type"))?,
            cpu_limit: r.get("cpu_limit"),
            cpu_units: r.get("cpu_units"),
            login_user: r.get("login_user"),
            password_login: r.get("password_login"),
            package_upgrade: r.get("package_upgrade"),
            serial_console: r.get("serial_console"),
            pinned_host_id: r.get("pinned_host_id"),
            desired_power: DesiredPower::parse(&r.get::<String, _>("desired_power"))?,
            security_group_ids: r.try_get("security_group_ids")?,
            backup_schedule: r
                .try_get::<Option<sqlx::types::Json<_>>, _>("backup_schedule")?
                .map(|json| json.0),
        },
        status: VmStatus {
            vmid,
            host_id: r.get("host_id"),
            boot_storage_id: r.get("boot_storage_id"),
            mac_address: r.get("mac_address"),
            private_ip: r.get("private_ip"),
            power_state: VmPowerState::parse(&r.get::<String, _>("power_state"))?,
            needs_restart: r.get("needs_restart"),
            pve_task_upid: r.get("pve_task_upid"),
            // Uptime is re-synced from Proxmox on every reconcile (MON-02), so
            // a freshly loaded row starts without it.
            uptime: None,
        },
    })
}

/// Loads the row; `Ok(None)` when the resource has no subtype row. Runs on
/// any executor: a pool, or a transaction's connection (issue #202).
pub async fn load<'e>(db: impl sqlx::PgExecutor<'e>, id: Uuid) -> Result<Option<VmRow>> {
    let row = sqlx::query(SELECT).bind(id).fetch_optional(db).await?;
    row.map(row_from).transpose()
}

/// Result of trying to record a placement.
#[derive(Debug, PartialEq, Eq)]
pub enum Placed {
    /// This call recorded the placement.
    Recorded,
    /// The VM already has a placement.
    AlreadyPlaced,
    /// The selected host or storage no longer fits the request.
    HostNoLongerFits(PlacementError),
}

/// Checks capacity and records placement and the derived MAC under row locks
/// acquired in host, VM, storage order. Refreshes the VM from its locked row.
pub async fn set_placement(
    pool: &PgPool,
    vm: &mut VmRow,
    placement: &Placement,
    overhead_mib: u32,
    mac: &MacAddress,
) -> Result<Placed> {
    let id = vm.id;
    let mut tx = pool.begin().await?;
    let candidate =
        nephos_store::hosts::lock_candidate(&mut tx, placement.host_id, overhead_mib).await?;
    // The query is the shared SELECT plus a fixed lock clause.
    let locked = sqlx::query(AssertSqlSafe(format!("{SELECT} for no key update of v")))
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(Error::RowMissing(id))?;
    *vm = row_from(locked)?;
    // A replay can find that its own reservation consumed the last capacity.
    if vm.status.host_id.is_some() {
        tx.rollback().await?;
        return Ok(Placed::AlreadyPlaced);
    }
    // A size edit may have committed while placement was waiting for a lock.
    let request = vm.spec.placement_request()?;
    let recheck = if let Some(mut host) = candidate {
        // Inventory can refresh the storage while we wait for the VM lock.
        // Use the sample read by FOR UPDATE, including after any lock wait.
        host.storages =
            nephos_store::hosts::lock_storage_candidate(&mut tx, host.id, placement.storage_id)
                .await?
                .into_iter()
                .collect();
        nephos_sched::place(
            &[host],
            &request,
            Thresholds::default(),
            ClusterLimits::default(),
        )
    } else {
        Err(PlacementError::UnknownHost)
    };
    if let Err(reason) = recheck {
        tx.rollback().await?;
        return Ok(Placed::HostNoLongerFits(reason));
    }

    sqlx::query(
        "update virtual_machines \
           set host_id = $2, boot_storage_id = $3, mac_address = $4::macaddr \
         where id = $1 and host_id is null",
    )
    .bind(id)
    .bind(placement.host_id)
    .bind(placement.storage_id)
    .bind(mac.as_str())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    vm.status.host_id = Some(placement.host_id);
    vm.status.boot_storage_id = Some(placement.storage_id);
    vm.status.mac_address = mac.to_string();
    Ok(Placed::Recorded)
}

/// Checkpoints (or clears) the UPID of the task a step is waiting on.
pub async fn set_task_upid<'e>(
    db: impl sqlx::PgExecutor<'e>,
    id: Uuid,
    upid: Option<&str>,
) -> Result<()> {
    sqlx::query("update virtual_machines set pve_task_upid = $2 where id = $1")
        .bind(id)
        .bind(upid)
        .execute(db)
        .await?;
    Ok(())
}

/// Syncs the observed power state. Guarded by `power_state <> $2` so an
/// unchanged state is not rewritten.
pub async fn set_power(pool: &PgPool, id: Uuid, state: VmPowerState) -> Result<bool> {
    let done = sqlx::query(
        "update virtual_machines set power_state = $2::vm_power_state \
         where id = $1 and power_state <> $2::vm_power_state",
    )
    .bind(id)
    .bind(state.as_str())
    .execute(pool)
    .await?;
    Ok(done.rows_affected() > 0)
}

/// Moves `desired_power` from `from` to `to`, only while it still holds
/// `from` (compare and set), so a user's newer request is never overwritten.
/// Returns whether this call made the change.
pub async fn set_desired_power(
    pool: &PgPool,
    id: Uuid,
    from: DesiredPower,
    to: DesiredPower,
) -> Result<bool> {
    let done = sqlx::query(
        "update virtual_machines set desired_power = $3 where id = $1 and desired_power = $2",
    )
    .bind(id)
    .bind(from.as_str())
    .bind(to.as_str())
    .execute(pool)
    .await?;
    Ok(done.rows_affected() > 0)
}

/// Records the rebuild checkpoint `step`: the step now due (IMG-12). Written
/// before the Proxmox call that step guards. Does nothing when no rebuild is
/// pending.
pub async fn set_rebuild_step<'e>(
    db: impl sqlx::PgExecutor<'e>,
    id: Uuid,
    step: &str,
) -> Result<()> {
    sqlx::query(
        "update virtual_machines set rebuild_step = $2 \
         where id = $1 and rebuild_build_id is not null",
    )
    .bind(id)
    .bind(step)
    .execute(db)
    .await?;
    Ok(())
}

/// Records the OS-disk volume ID before the swap, once only: a value that is
/// already there is never overwritten. Returns the recorded value (`None`
/// when no rebuild is pending).
pub async fn record_rebuild_old_volid<'e>(
    db: impl sqlx::PgExecutor<'e>,
    id: Uuid,
    volid: &str,
) -> Result<Option<String>> {
    let recorded: Option<Option<String>> = sqlx::query_scalar(
        "update virtual_machines set rebuild_old_volid = coalesce(rebuild_old_volid, $2) \
         where id = $1 and rebuild_build_id is not null returning rebuild_old_volid",
    )
    .bind(id)
    .bind(volid)
    .fetch_optional(db)
    .await?;
    Ok(recorded.flatten())
}

/// Clears the four `rebuild_*` columns together (the database requires the
/// request and its time to be both null or both set), but only while the
/// request is still for `build`. Returns whether this call cleared it.
pub async fn clear_rebuild<'e>(
    db: impl sqlx::PgExecutor<'e>,
    id: Uuid,
    build: Uuid,
) -> Result<bool> {
    let done = sqlx::query(
        "update virtual_machines set rebuild_build_id = null, rebuild_requested_at = null, \
         rebuild_old_volid = null, rebuild_step = null \
         where id = $1 and rebuild_build_id = $2",
    )
    .bind(id)
    .bind(build)
    .execute(db)
    .await?;
    Ok(done.rows_affected() > 0)
}
