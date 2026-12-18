//! Admit a snapshot restore as a new VM and queue its reconcile job.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use nephos_core::resource::is_valid_name;
use nephos_ipam::{DEFAULT_VMID_MIN, VmidPurpose, allocate_vmid_in};
use nephos_prov_vm::{MacAddress, VmAddressReservation};
use serde::Deserialize;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Caller, Error, project_member};
use crate::resources::Accepted;
use crate::resources::handlers::{ApiError, enqueue_reconcile, name_error};
use crate::resources::vm::quota::{Usage, enforce};

/// The name of the new Virtual Machine in the source project.
#[derive(Debug, Deserialize, ToSchema)]
pub struct RestoreSnapshotRequest {
    /// A DNS-compatible resource name.
    pub name: String,
}

/// Restore the snapshot as a new Virtual Machine in the same project.
#[utoipa::path(
    post,
    path = "/api/projects/{id}/vm/{vm}/snapshots/{snapshot}/restore",
    tag = "resources",
    params(
        ("id" = Uuid, Path, description = "The project's id"),
        ("vm" = Uuid, Path, description = "The source Virtual Machine's id"),
        ("snapshot" = Uuid, Path, description = "The snapshot's id"),
    ),
    request_body = RestoreSnapshotRequest,
    responses(
        (status = 202, description = "Accepted; watch the operation", body = Accepted),
        (status = 400, description = "Invalid Virtual Machine name", body = crate::auth::ErrorView),
        (status = 401, description = "Not signed in", body = crate::auth::ErrorView),
        (status = 403, description = "Viewers cannot restore", body = crate::auth::ErrorView),
        (status = 404, description = "No such project, Virtual Machine or snapshot", body = crate::auth::ErrorView),
        (status = 409, description = "Destination name is taken or source is unavailable", body = crate::auth::ErrorView),
        (status = 422, description = "Quota or address allocation refused", body = crate::auth::ErrorView),
    )
)]
pub async fn restore_vm_snapshot(
    State(state): State<AppState>,
    caller: Caller,
    Path((project, vm, snapshot)): Path<(Uuid, Uuid, Uuid)>,
    Json(body): Json<RestoreSnapshotRequest>,
) -> Result<(StatusCode, Json<Accepted>), ApiError> {
    let pool = state.db().pool();
    let member = project_member(pool, &caller, project).await?;
    member.require_write()?;
    if !is_valid_name(&body.name) {
        return Err(Error::BadRequest("invalid Virtual Machine name").into());
    }
    let mut tx = pool.begin().await?;
    nephos_store::projects::lock_for_resource_write(&mut tx, project)
        .await
        .map_err(Error::from)?;
    let (subnet, host, image, vcpu, memory, disk): (
        Uuid,
        Option<Uuid>,
        Option<Uuid>,
        i16,
        i32,
        i32,
    ) = sqlx::query_as(
        "select v.subnet_id, v.host_id, v.image_build_id, v.vcpu, v.memory_mib, v.boot_disk_gib
         from snapshots s join virtual_machines v on v.id = s.vm_id
         join resources r on r.id = v.id
         where s.id = $1 and v.id = $2 and r.project_id = $3 and r.deleting_at is null
         for share of s, r",
    )
    .bind(snapshot)
    .bind(vm)
    .bind(project)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(Error::NotFound)?;
    if image.is_none() || host.is_none() {
        return Err(
            Error::Conflict("restore requires a placed, image-backed Virtual Machine").into(),
        );
    }

    let resource_id = Uuid::now_v7();
    let mut address = VmAddressReservation::lock(&mut tx, subnet)
        .await
        .map_err(address_error)?;
    let conn = address.connection();
    sqlx::query(
        "insert into resources (id, project_id, kind, name, created_by)
         values ($1, $2, 'vm', $3, $4)",
    )
    .bind(resource_id)
    .bind(project)
    .bind(&body.name)
    .bind(caller.id())
    .execute(&mut *conn)
    .await
    .map_err(name_error)?;
    enforce(
        conn,
        resource_id,
        Usage {
            vcpu: i64::from(vcpu),
            memory_mib: i64::from(memory),
            disk_gib: i64::from(disk),
        },
    )
    .await?;
    let floor: Option<i32> =
        sqlx::query_scalar("select vmid_min from proxmox_connections order by id limit 1")
            .fetch_optional(&mut *conn)
            .await?;
    let vmid = allocate_vmid_in(conn, VmidPurpose::Vm, floor.unwrap_or(DEFAULT_VMID_MIN))
        .await
        .map_err(|e| ApiError::InvalidSpec(format!("no VMID could be allocated: {e}"), None))?;
    sqlx::query(
        "insert into virtual_machines (id, vmid, subnet_id, image_build_id,
             vcpu, memory_mib, boot_disk_gib, boot_storage_class_id, cpu_type, cpu_limit, cpu_units,
             mac_address, login_user, password_login, serial_console, desired_power, restore_snapshot_id)
         select $1, $2, subnet_id, image_build_id, vcpu, memory_mib, boot_disk_gib,
             boot_storage_class_id, cpu_type, cpu_limit, cpu_units, $3::macaddr, login_user,
             false, serial_console, 'stopped', $4 from virtual_machines where id = $5",
    )
    .bind(resource_id)
    .bind(vmid)
    .bind(MacAddress::from_uuid(resource_id).as_str())
    .bind(snapshot)
    .bind(vm)
    .execute(&mut *conn)
    .await?;
    // Apply the same saved SSH keys to the copy, without duplicating any saved password.
    sqlx::query(
        "insert into vm_ssh_keys (vm_id, fingerprint, public_key, source, ssh_key_id, for_user_id)
         select $1, fingerprint, public_key, source, ssh_key_id, for_user_id
         from vm_ssh_keys where vm_id = $2",
    )
    .bind(resource_id)
    .bind(vm)
    .execute(conn)
    .await?;
    address.allocate(resource_id).await.map_err(address_error)?;
    // The engine rehydrates the copy from `resources.spec` (#1027).
    crate::resources::vm::sync_resource_spec(&mut tx, resource_id).await?;
    let operation_id = sqlx::query_scalar(
        "insert into operations (project_id, resource_id, resource_kind, resource_name, action,
                                 actor_id, target_generation)
         values ($1, $2, 'vm', $3, 'create', $4, 1) returning id",
    )
    .bind(project)
    .bind(resource_id)
    .bind(&body.name)
    .bind(caller.id())
    .fetch_one(&mut *tx)
    .await?;
    enqueue_reconcile(&mut tx, resource_id, operation_id).await?;
    tx.commit().await?;
    Ok((
        StatusCode::ACCEPTED,
        Json(Accepted {
            resource_id,
            operation_id: Some(operation_id),
        }),
    ))
}

fn address_error(error: nephos_prov_vm::Error) -> ApiError {
    match error {
        nephos_prov_vm::Error::Ipam(nephos_ipam::Error::Exhausted(_)) => {
            ApiError::InvalidSpec("the subnet has no free addresses".to_owned(), None)
        }
        nephos_prov_vm::Error::Ipam(nephos_ipam::Error::Contended(_)) => {
            Error::Conflict("the subnet address reservation changed; try again").into()
        }
        error => Error::Internal(error.to_string()).into(),
    }
}
