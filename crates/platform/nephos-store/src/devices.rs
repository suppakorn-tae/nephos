//! Devices and their per-project access (DEV-02, DEV-03): Nephos's record
//! of Proxmox-mapped PCIe/USB hardware (`devices`, one row per
//! `pve_mapping`) and which project may use each one
//! (`project_device_access`). A device has at most one holder project at a
//! time: [`grant`] refuses a second holder and writes nothing, and both
//! [`grant`] and [`revoke`] are idempotent — a refused or repeated call
//! leaves the tables exactly as they were.

use sqlx::{AssertSqlSafe, PgPool};
use uuid::Uuid;

/// The kind of mapped hardware; mirrors the `device_kind` enum.
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    Hash,
    sqlx::Type,
    serde::Serialize,
    serde::Deserialize,
    utoipa::ToSchema,
)]
#[sqlx(type_name = "device_kind", rename_all = "lowercase")]
#[serde(rename_all = "lowercase")]
pub enum DeviceKind {
    /// A graphics processing unit (DEV-03, DEV-04).
    Gpu,
    /// A PCI device other than a GPU.
    Pci,
    /// A USB device.
    Usb,
}

/// Why a device operation was refused. Every message is sanitized: it names
/// the conflict, never a database detail.
#[derive(Debug, thiserror::Error)]
pub enum DeviceError {
    /// No host has this id.
    #[error("no host has this id")]
    HostNotFound,
    /// No device has this id.
    #[error("no device has this id")]
    DeviceNotFound,
    /// No project has this id.
    #[error("no project has this id")]
    ProjectNotFound,
    /// The project is being deleted; it cannot take a new device.
    #[error("the project is being deleted")]
    ProjectDeleting,
    /// A device is already registered for this Proxmox mapping, and the new
    /// values differ from the stored device.
    #[error("a device is already registered for this Proxmox mapping")]
    MappingRegistered,
    /// The device is already granted to another project (DEV-02: one holder
    /// at a time). Nothing was written.
    #[error("the device is already granted to another project")]
    SecondHolder,
    /// The database refused the query.
    #[error(transparent)]
    Sql(#[from] sqlx::Error),
}

/// `Result` with the device error attached.
pub type Result<T> = std::result::Result<T, DeviceError>;

/// A new device to register: one Proxmox resource mapping (#788) and the
/// host whose Proxmox node carries it.
#[derive(Clone, Debug)]
pub struct NewDevice {
    /// The host whose Proxmox node carries the mapping.
    pub host_id: Uuid,
    /// The Proxmox resource mapping id, e.g. `pci_0000:06:00.0` or `usb0`.
    pub pve_mapping: String,
    /// The kind of hardware.
    pub kind: DeviceKind,
    /// The display name.
    pub name: String,
}

/// One `devices` row: the Proxmox-mapped device as Nephos records it.
#[derive(Clone, Debug, sqlx::FromRow)]
pub struct Device {
    /// Row id (UUIDv7).
    pub id: Uuid,
    /// The host that carries the device; a device pins its VM to this host.
    pub host_id: Uuid,
    /// The Proxmox resource mapping id; unique cluster-wide.
    pub pve_mapping: String,
    /// The kind of hardware.
    pub kind: DeviceKind,
    /// The display name.
    pub name: String,
    /// The Virtual Machine the device is attached to, if any (DEV-01).
    pub vm_id: Option<Uuid>,
}

/// A device together with its current holder project and attached Virtual
/// Machine, as the list views show it. The `holder_*` fields are null while
/// no project holds the device; the `vm_*` fields are null while no VM is
/// attached (the device is free to pick, DEV-03).
#[derive(Clone, Debug, sqlx::FromRow)]
pub struct DeviceWithAccess {
    /// Row id.
    pub id: Uuid,
    /// The host that carries the device.
    pub host_id: Uuid,
    /// The Proxmox resource mapping id.
    pub pve_mapping: String,
    /// The kind of hardware.
    pub kind: DeviceKind,
    /// The display name.
    pub name: String,
    /// The project that holds the device, if any (DEV-02: one holder).
    pub holder_project_id: Option<Uuid>,
    /// The holder project's name, when a project holds the device.
    pub holder_project_name: Option<String>,
    /// The Virtual Machine the device is attached to, if any.
    pub vm_id: Option<Uuid>,
    /// The attached VM's name, when a VM holds the device.
    pub vm_name: Option<String>,
}

/// The outcome of a [`grant`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GrantOutcome {
    /// This call created the grant row.
    Granted,
    /// The project already held this device; nothing changed (idempotent).
    AlreadyHeld,
}

/// The columns every access-joined query selects, under the `d` alias.
const VIEW_FIELDS: &str = "d.id, d.host_id, d.pve_mapping, d.kind, d.name, \
                            d.vm_id, a.project_id as holder_project_id, \
                            p.name as holder_project_name, vr.name as vm_name";

/// The joins every access-joined query uses: the holder project (if any)
/// and the attached VM's resource row (if any).
const VIEW_JOINS: &str = "left join project_device_access a \
                          on a.device_id = d.id \
                          left join projects p on p.id = a.project_id \
                          left join virtual_machines vm on vm.id = d.vm_id \
                          left join resources vr on vr.id = vm.id";

/// Registers one Proxmox-mapped device (DEV-01's record side). Idempotent:
/// registering the same mapping again with the same host, kind and name
/// returns the stored row; the same mapping with different values is
/// refused (`MappingRegistered`) and never overwrites the stored device.
/// A mapping already taken by another row is refused the same way.
pub async fn register(db: &PgPool, new: &NewDevice) -> Result<Device> {
    let host_exists: Option<Uuid> = sqlx::query_scalar("select id from hosts where id = $1")
        .bind(new.host_id)
        .fetch_optional(db)
        .await?;
    if host_exists.is_none() {
        return Err(DeviceError::HostNotFound);
    }
    let inserted = sqlx::query_as::<_, Device>(
        "insert into devices (host_id, pve_mapping, kind, name) \
         values ($1, $2, $3, $4) \
         on conflict (pve_mapping) do nothing \
         returning id, host_id, pve_mapping, kind, name, vm_id",
    )
    .bind(new.host_id)
    .bind(&new.pve_mapping)
    .bind(new.kind)
    .bind(&new.name)
    .fetch_optional(db)
    .await?;
    if let Some(device) = inserted {
        return Ok(device);
    }
    // The mapping is registered already: the same values are a no-op, so
    // running the call twice gives the same result (ARC-03).
    let existing = sqlx::query_as::<_, Device>(
        "select id, host_id, pve_mapping, kind, name, vm_id \
         from devices where pve_mapping = $1",
    )
    .bind(&new.pve_mapping)
    .fetch_optional(db)
    .await?
    .ok_or(DeviceError::MappingRegistered)?;
    if existing.host_id == new.host_id && existing.kind == new.kind && existing.name == new.name {
        return Ok(existing);
    }
    Err(DeviceError::MappingRegistered)
}

/// One device by id, without the access joins.
pub async fn get(db: &PgPool, id: Uuid) -> Result<Option<Device>> {
    sqlx::query_as::<_, Device>(
        "select id, host_id, pve_mapping, kind, name, vm_id from devices where id = $1",
    )
    .bind(id)
    .fetch_optional(db)
    .await
    .map_err(DeviceError::Sql)
}

/// The device attached to a Virtual Machine, if any (DEV-01/02: a device has
/// at most one holder and a VM holds at most one device). `None` when no
/// device is attached to `vm_id`.
pub async fn device_attached_to_vm(db: &PgPool, vm_id: Uuid) -> Result<Option<Device>> {
    sqlx::query_as::<_, Device>(
        "select id, host_id, pve_mapping, kind, name, vm_id from devices where vm_id = $1",
    )
    .bind(vm_id)
    .fetch_optional(db)
    .await
    .map_err(DeviceError::Sql)
}

/// One device with its holder project and attached VM, for the route
/// answers; `None` when no device has this id.
pub async fn view(db: &PgPool, id: Uuid) -> Result<Option<DeviceWithAccess>> {
    // The fragments are compile-time constants, so the statement is safe.
    let sql = AssertSqlSafe(format!(
        "select {VIEW_FIELDS} from devices d {VIEW_JOINS} where d.id = $1"
    ));
    sqlx::query_as::<_, DeviceWithAccess>(sql)
        .bind(id)
        .fetch_optional(db)
        .await
        .map_err(DeviceError::Sql)
}

/// Every device with its holder project and attached VM, for the admin
/// listing (DEV-02 shows at most one holder per device).
pub async fn list(db: &PgPool) -> Result<Vec<DeviceWithAccess>> {
    let sql = AssertSqlSafe(format!(
        "select {VIEW_FIELDS} from devices d {VIEW_JOINS} order by d.name, d.id"
    ));
    sqlx::query_as::<_, DeviceWithAccess>(sql)
        .fetch_all(db)
        .await
        .map_err(DeviceError::Sql)
}

/// The devices a project may use (DEV-03): the Create VM device pick lists
/// these and places the VM on the device's host. A device with a `vm_id`
/// is attached to a VM already; the rest are free.
pub async fn for_project(db: &PgPool, project_id: Uuid) -> Result<Vec<DeviceWithAccess>> {
    let sql = AssertSqlSafe(format!(
        "select {VIEW_FIELDS} from devices d \
         join project_device_access a on a.device_id = d.id \
         join projects p on p.id = a.project_id \
         left join virtual_machines vm on vm.id = d.vm_id \
         left join resources vr on vr.id = vm.id \
         where a.project_id = $1 \
         order by d.name, d.id"
    ));
    sqlx::query_as::<_, DeviceWithAccess>(sql)
        .bind(project_id)
        .fetch_all(db)
        .await
        .map_err(DeviceError::Sql)
}

/// Grants a device to a project (DEV-03). One holder at a time (DEV-02): a
/// device granted to another project is refused (`SecondHolder`) and nothing
/// is written. One transaction under an advisory lock on the device, so two
/// grants racing on the same device serialise — the loser sees the winner's
/// holder row and is refused. Granting a device the project already holds
/// changes nothing and answers `AlreadyHeld` (idempotent).
pub async fn grant(db: &PgPool, device_id: Uuid, project_id: Uuid) -> Result<GrantOutcome> {
    let mut tx = db.begin().await?;
    // The lock serialises the grants of one device until the commit; a
    // hash collision only makes two unrelated devices wait, never wrong.
    sqlx::query("select pg_advisory_xact_lock(hashtext($1::text))")
        .bind(device_id)
        .execute(&mut *tx)
        .await?;
    let device: Option<Uuid> = sqlx::query_scalar("select id from devices where id = $1")
        .bind(device_id)
        .fetch_optional(&mut *tx)
        .await?;
    if device.is_none() {
        return Err(DeviceError::DeviceNotFound);
    }
    let project: Option<Option<time::OffsetDateTime>> =
        sqlx::query_scalar("select deleting_at from projects where id = $1")
            .bind(project_id)
            .fetch_optional(&mut *tx)
            .await?;
    match project {
        None => return Err(DeviceError::ProjectNotFound),
        Some(Some(_)) => return Err(DeviceError::ProjectDeleting),
        Some(None) => {}
    }
    let holder: Option<Uuid> =
        sqlx::query_scalar("select project_id from project_device_access where device_id = $1")
            .bind(device_id)
            .fetch_optional(&mut *tx)
            .await?;
    if let Some(holder) = holder {
        if holder == project_id {
            return Ok(GrantOutcome::AlreadyHeld);
        }
        return Err(DeviceError::SecondHolder);
    }
    sqlx::query(
        "insert into project_device_access (device_id, project_id) \
         values ($1, $2) on conflict (device_id, project_id) do nothing",
    )
    .bind(device_id)
    .bind(project_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(GrantOutcome::Granted)
}

/// Revokes a project's access to a device (DEV-03). Idempotent: revoking a
/// grant that is not there removes nothing and answers the same result.
/// The device's attachment to a Virtual Machine (#790's step) is not
/// touched here.
pub async fn revoke(db: &PgPool, device_id: Uuid, project_id: Uuid) -> Result<bool> {
    let deleted =
        sqlx::query("delete from project_device_access where device_id = $1 and project_id = $2")
            .bind(device_id)
            .bind(project_id)
            .execute(db)
            .await?;
    Ok(deleted.rows_affected() > 0)
}

#[cfg(test)]
#[path = "devices_tests.rs"]
mod tests;
