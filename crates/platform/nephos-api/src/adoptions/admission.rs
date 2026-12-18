//! Reserve the pending Virtual Machine and source slot in the admission transaction.

use nephos_ipam::{DEFAULT_VMID_MIN, VmidPurpose, allocate_vmid_in};
use nephos_prov_vm::{MacAddress, VmAddressReservation};
use pve_client::AdoptionCandidate;
use sqlx::{PgConnection, Postgres, Transaction};
use uuid::Uuid;

use super::{AdoptionError, StartAdoption};
use crate::auth::Error;
use crate::resources::SpecError;
use crate::resources::vm::quota::{Usage, enforce};

const UNSUPPORTED_DISK: Error =
    Error::Conflict("source disk sizes or storage classes could not be determined");

pub(super) async fn reserve(
    tx: &mut Transaction<'_, Postgres>,
    body: &StartAdoption,
    source: &AdoptionCandidate,
    vmid_min: u32,
    actor: Uuid,
) -> Result<(Uuid, Uuid), AdoptionError> {
    let source_identity = source
        .identity
        .as_ref()
        .map(|identity| format!("{}:{}", identity.smbios_uuid, identity.config_digest))
        .filter(|identity| valid_identity(identity))
        .ok_or(Error::Conflict("source has no verifiable identity"))?;
    let source_vmid = i32::try_from(source.vmid)
        .ok()
        .filter(|_| source.vmid == body.source_vmid)
        .ok_or(AdoptionError::Unavailable)?;
    let vcpu = source
        .vcpu
        .and_then(|vcpu| i16::try_from(vcpu).ok())
        .filter(|cores| *cores > 0)
        .ok_or(Error::Conflict("source CPU count is unavailable"))?;
    let memory = source
        .memory_mib
        .and_then(|memory| i32::try_from(memory).ok())
        .filter(|memory| *memory >= 256)
        .ok_or(Error::Conflict("source memory is unavailable"))?;

    let conn = &mut **tx;
    nephos_store::projects::lock_for_resource_write(conn, body.project_id)
        .await
        .map_err(|err| match err {
            nephos_store::projects::Error::NotFound => {
                AdoptionError::Missing("destination project not found")
            }
            nephos_store::projects::Error::Deleting => {
                Error::Conflict("destination project is being deleted").into()
            }
            other => Error::Internal(other.to_string()).into(),
        })?;
    check_subnet(conn, body).await?;
    let source_reserved: bool =
        sqlx::query_scalar("select exists (select 1 from vmids where vmid = $1)")
            .bind(source_vmid)
            .fetch_one(&mut *conn)
            .await?;
    if source_reserved {
        return Err(Error::Conflict("the source VMID is reserved by Nephos").into());
    }
    let adoption: Uuid = sqlx::query_scalar(
        "insert into adoptions (project_id, source_vmid, source_node, source_identity, method, requested_by)
         values ($1, $2, $3, $4, 'full_clone', $5)
         on conflict (source_vmid) where status in ('copying', 'awaiting_confirm', 'failed')
         do nothing returning id",
    ).bind(body.project_id).bind(source_vmid).bind(&source.node).bind(source_identity).bind(actor)
        .fetch_optional(&mut *conn).await?
        .ok_or(Error::Conflict("the source already has an unresolved adoption"))?;

    let vm = Uuid::now_v7();
    sqlx::query(
        "insert into resources (id, project_id, kind, name, created_by)
         values ($1, $2, 'vm', $3, $4)",
    )
    .bind(vm)
    .bind(body.project_id)
    .bind(&body.name)
    .bind(actor)
    .execute(&mut *conn)
    .await
    .map_err(|error| {
        if error
            .as_database_error()
            .is_some_and(|e| e.is_unique_violation())
        {
            Error::Conflict("a Virtual Machine with this name already exists in the project").into()
        } else {
            AdoptionError::Sql(error)
        }
    })?;

    let (storage, disk) = source_storage(conn, source).await?;
    let mut reservation = VmAddressReservation::lock(tx, body.subnet_id)
        .await
        .map_err(address_error)?;
    let conn = reservation.connection();
    let floor = i32::try_from(vmid_min)
        .map_err(|_| AdoptionError::Unavailable)?
        .max(DEFAULT_VMID_MIN);
    let mut vmid = allocate_vmid_in(conn, VmidPurpose::Vm, floor)
        .await
        .map_err(vmid_error)?;
    if vmid == source_vmid {
        // Keep this VMID out of the allocator until the destination has a slot.
        vmid = allocate_vmid_in(conn, VmidPurpose::Vm, floor)
            .await
            .map_err(vmid_error)?;
        nephos_ipam::release_vmid_in(conn, source_vmid)
            .await
            .map_err(vmid_error)?;
    }
    enforce(
        conn,
        vm,
        Usage {
            vcpu: i64::from(vcpu),
            memory_mib: i64::from(memory),
            disk_gib: i64::from(disk),
        },
    )
    .await
    .map_err(|error| match error {
        SpecError::Database(error) => AdoptionError::Sql(error),
        _ => Error::Conflict("the project has insufficient Virtual Machine quota").into(),
    })?;

    sqlx::query(
        "insert into virtual_machines (id, vmid, subnet_id, boot_storage_class_id, vcpu,
                                       memory_mib, boot_disk_gib, mac_address, login_user,
                                       desired_power, power_state, package_upgrade, serial_console)
         values ($1, $2, $3, $4, $5, $6, $7, $8::macaddr, 'root', 'stopped', 'stopped', false, false)",
    ).bind(vm).bind(vmid).bind(body.subnet_id).bind(storage).bind(vcpu).bind(memory).bind(disk)
        .bind(MacAddress::from_uuid(vm).as_str()).execute(&mut *conn).await?;
    reservation.allocate(vm).await.map_err(address_error)?;
    // The engine loads the VM from `resources.spec` when it deletes it (#1027).
    crate::resources::vm::sync_resource_spec(tx, vm)
        .await
        .map_err(|error| match error {
            SpecError::Database(error) => AdoptionError::Sql(error),
            other => Error::Internal(other.to_string()).into(),
        })?;
    sqlx::query("update adoptions set vm_id = $2 where id = $1")
        .bind(adoption)
        .bind(vm)
        .execute(&mut **tx)
        .await?;
    Ok((adoption, vm))
}

fn address_error(error: nephos_prov_vm::Error) -> AdoptionError {
    use nephos_ipam::Error as IpamError;
    use nephos_prov_vm::Error as VmError;

    match error {
        VmError::Ipam(IpamError::Exhausted(_)) => {
            Error::Conflict("destination subnet has no free private addresses").into()
        }
        VmError::Ipam(IpamError::Contended(_)) => AdoptionError::AddressContended,
        VmError::Ipam(IpamError::Sql(error)) | VmError::Db(error) => AdoptionError::Sql(error),
        other => Error::Internal(other.to_string()).into(),
    }
}

async fn check_subnet(conn: &mut PgConnection, body: &StartAdoption) -> Result<(), AdoptionError> {
    let (project, ready): (Uuid, bool) = sqlx::query_as(
        "select r.project_id,
                r.phase = 'ready' and r.deleting_at is null and
                v.phase = 'ready' and v.deleting_at is null and v.project_id = r.project_id
         from subnets s join resources r on r.id = s.id
         join resources v on v.id = s.vpc_id where s.id = $1 for share of r, v",
    )
    .bind(body.subnet_id)
    .fetch_optional(conn)
    .await?
    .ok_or(AdoptionError::Missing("destination subnet not found"))?;
    if project != body.project_id || !ready {
        return Err(
            Error::Conflict("destination subnet is outside the project or unavailable").into(),
        );
    }
    Ok(())
}

async fn source_storage(
    conn: &mut PgConnection,
    source: &AdoptionCandidate,
) -> Result<(Uuid, i32), AdoptionError> {
    let mut stores = Vec::new();
    let mut total = 0_i32;
    for (slot, disk) in &source.disks {
        if slot.starts_with("efidisk")
            || slot.starts_with("tpmstate")
            || disk.split(',').any(|part| part == "media=cdrom")
        {
            continue;
        }
        let volume = disk.split(',').next().ok_or(UNSUPPORTED_DISK)?;
        let (store, _) = volume.split_once(':').ok_or(UNSUPPORTED_DISK)?;
        let size = disk
            .split(',')
            .find_map(|part| part.strip_prefix("size="))
            .and_then(disk_gib)
            .ok_or(UNSUPPORTED_DISK)?;
        stores.push(store);
        total = total.checked_add(size).ok_or(UNSUPPORTED_DISK)?;
    }
    if stores.is_empty() {
        return Err(UNSUPPORTED_DISK.into());
    }
    stores.sort_unstable();
    stores.dedup();
    let mut classes = sqlx::query_scalar::<_, Option<Uuid>>(
        "select s.storage_class_id from host_storages s join hosts h on h.id = s.host_id
         where h.pve_node = $1 and s.pve_storage = any($2)",
    )
    .bind(&source.node)
    .bind(&stores)
    .fetch_all(conn)
    .await?;
    if classes.len() != stores.len() {
        return Err(UNSUPPORTED_DISK.into());
    }
    classes.dedup();
    match classes.as_slice() {
        [Some(class)] => Ok((*class, total)),
        _ => Err(UNSUPPORTED_DISK.into()),
    }
}

fn disk_gib(value: &str) -> Option<i32> {
    let (number, scale) = match value.as_bytes().last()? {
        b'K' => (value.strip_suffix('K')?, 1.0 / 1_048_576.0),
        b'M' => (value.strip_suffix('M')?, 1.0 / 1024.0),
        b'G' => (value.strip_suffix('G')?, 1.0),
        b'T' => (value.strip_suffix('T')?, 1024.0),
        _ => (value, 1.0 / 1_073_741_824.0),
    };
    let size = (number.parse::<f64>().ok()? * scale).ceil();
    (1.0..=f64::from(i32::MAX))
        .contains(&size)
        .then_some(size as i32)
}

fn vmid_error(error: nephos_ipam::Error) -> AdoptionError {
    match error {
        nephos_ipam::Error::Sql(sql)
            if !sql
                .as_database_error()
                .is_some_and(|e| e.is_check_violation()) =>
        {
            sql.into()
        }
        _ => Error::Conflict("no destination VMID could be reserved").into(),
    }
}

pub(super) fn valid_identity(value: &str) -> bool {
    value.split_once(':').is_some_and(|(uuid, digest)| {
        Uuid::parse_str(uuid).is_ok_and(|id| !id.is_nil())
            && digest.len() == 40
            && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
    })
}
