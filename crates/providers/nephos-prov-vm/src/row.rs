//! The `virtual_machines` row as the provider reads and writes it.
//!
//! The row is the source of truth between calls (ARC-03): every update is a
//! guarded, idempotent statement, so a retry after a crash sees the same
//! values and applies nothing twice.

use sqlx::PgPool;
use uuid::Uuid;

use crate::error::{Error, Result};
use crate::mac::MacAddress;
use crate::spec::{CpuType, DesiredPower, VmPowerState, VmSpec, VmStatus};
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
}

const SELECT: &str = "select v.id, r.name, r.project_id, v.vmid, v.subnet_id, v.host_id, \
                      v.pinned_host_id, v.image_build_id, v.shape_id, v.vcpu, v.memory_mib, \
                      v.boot_disk_gib, v.boot_storage_class_id, v.boot_storage_id, \
                      v.cpu_type::text as cpu_type, v.cpu_limit::float8 as cpu_limit, \
                      v.cpu_units, v.mac_address::text as mac_address, \
                      v.private_ip::text as private_ip, v.login_user, v.password_login, \
                      v.package_upgrade, v.serial_console, \
                      v.power_state::text as power_state, v.needs_restart, v.pve_task_upid, \
                      v.desired_power \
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
        spec: VmSpec {
            project_id: ProjectId::from_uuid(r.get("project_id")),
            image_build_id: r.get("image_build_id"),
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

/// Marks the placement: host, boot storage and the derived MAC. Guarded by
/// `host_id IS NULL`, so a retry after the update (or a concurrent worker)
/// changes nothing. Returns whether this call made the change.
pub async fn set_placement(
    pool: &PgPool,
    id: Uuid,
    host_id: Uuid,
    storage_id: Uuid,
    mac: &MacAddress,
) -> Result<bool> {
    let done = sqlx::query(
        "update virtual_machines \
           set host_id = $2, boot_storage_id = $3, mac_address = $4::macaddr \
         where id = $1 and host_id is null",
    )
    .bind(id)
    .bind(host_id)
    .bind(storage_id)
    .bind(mac.as_str())
    .execute(pool)
    .await?;
    Ok(done.rows_affected() > 0)
}

/// Checkpoints (or clears) the UPID of the task a step is waiting on.
pub async fn set_task_upid(pool: &PgPool, id: Uuid, upid: Option<&str>) -> Result<()> {
    sqlx::query("update virtual_machines set pve_task_upid = $2 where id = $1")
        .bind(id)
        .bind(upid)
        .execute(pool)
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
