//! Rebuild a Virtual Machine's OS disk from the newest build of its image (IMG-12).
//!
//! `POST /api/projects/{id}/vm/{vm}/rebuild` records the request on the
//! `virtual_machines` row (`rebuild_build_id`, `rebuild_requested_at`), pins
//! the VM to that build (`image_build_id`) and queues a reconcile job; the
//! provider (#786) does the disk work and clears the request. The caller
//! confirms by typing the VM's name. The VM detail view shows what a rebuild
//! would use (`rebuild`) and whether one is already pending (`rebuild_pending`).

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use nephos_store::audit::{self, ActorKind, NewAuditEntry, Outcome};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::PgPool;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Caller, Error, ErrorView, project_member};
use crate::resources::Accepted;
use crate::resources::handlers::{ApiError, enqueue_reconcile};

/// Path of `POST /api/projects/{id}/vm/{vm}/rebuild`.
pub const VM_REBUILD_PATH: &str = "/api/projects/{id}/vm/{vm}/rebuild";

/// The body of the rebuild route: the Virtual Machine's name, typed to confirm.
#[derive(Debug, Deserialize, ToSchema)]
pub struct RebuildVmRequest {
    /// The Virtual Machine's own name; anything else is refused.
    pub confirm_name: String,
}

/// The newest image build a rebuild would reinstall the OS disk from.
#[derive(Debug, Serialize, ToSchema)]
pub struct RebuildTargetView {
    /// The build's id.
    pub build_id: Uuid,
    /// The build's serial, e.g. `20261203`.
    pub serial: String,
}

/// What the VM detail view says about rebuilding: the newest build, if one
/// qualifies, and whether a rebuild is already pending.
#[derive(Debug, Default)]
pub(in crate::resources) struct RebuildInfo {
    pub(in crate::resources) target: Option<RebuildTargetView>,
    pub(in crate::resources) pending: bool,
}

/// The rebuild fields of one Virtual Machine's detail view. The VM exists
/// (the caller loaded it); an adopted VM (no image build) has no target.
pub(in crate::resources) async fn detail_info(
    pool: &PgPool,
    vm: Uuid,
) -> Result<RebuildInfo, Error> {
    let (build, pending): (Option<Uuid>, bool) = sqlx::query_as(
        "select image_build_id, rebuild_build_id is not null \
         from virtual_machines where id = $1",
    )
    .bind(vm)
    .fetch_optional(pool)
    .await?
    .unwrap_or((None, false));
    let target = match build {
        Some(build) => nephos_store::image_builds::latest_build_for(pool, build)
            .await?
            .map(|(build_id, serial)| RebuildTargetView { build_id, serial }),
        None => None,
    };
    Ok(RebuildInfo { target, pending })
}

/// A Virtual Machine's state as the rebuild admission reads it, under lock.
#[derive(sqlx::FromRow)]
struct Locked {
    name: String,
    deleting: bool,
    image_build_id: Option<Uuid>,
    rebuild_pending: bool,
}

/// Whether a restore touching this Virtual Machine is still cloning: the VM
/// is itself a restore that has not finished its clone, or a restore from one
/// of its snapshots has not. The same rule as the snapshot delete guard
/// (`Cloned` condition not yet true, phase not `error`).
async fn restore_in_flight(conn: &mut sqlx::PgConnection, vm: Uuid) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "select exists (
            select 1 from virtual_machines v join resources r on r.id = v.id
            where (v.id = $1 and v.restore_snapshot_id is not null
                   or v.restore_snapshot_id in (select id from snapshots where vm_id = $1))
              and r.phase <> 'error'
              and not exists (
                select 1 from resource_conditions c where c.resource_id = v.id
                and c.type = 'Cloned' and c.status = 'true')
        )",
    )
    .bind(vm)
    .fetch_one(conn)
    .await
}

/// `POST /api/projects/{id}/vm/{vm}/rebuild` rebuild the OS disk from the
/// newest build of the Virtual Machine's image; answers `202` with the operation.
///
/// The request is confirmed by typing the VM's name. Asking for the build the
/// VM already runs is allowed; it reinstalls the OS disk.
#[utoipa::path(
    post,
    path = "/api/projects/{id}/vm/{vm}/rebuild",
    tag = "resources",
    params(
        ("id" = Uuid, Path, description = "The project's id"),
        ("vm" = Uuid, Path, description = "The Virtual Machine's id"),
    ),
    request_body = RebuildVmRequest,
    responses(
        (status = 202, description = "Accepted; watch the operation", body = Accepted),
        (status = 403, description = "Viewers cannot rebuild", body = ErrorView),
        (status = 404, description = "Not a member, or no such Virtual Machine in the project", body = ErrorView),
        (status = 409, description = "A rebuild is already pending, the Virtual Machine is being deleted or restored, has snapshots, or no build of its image qualifies", body = ErrorView),
        (status = 422, description = "The typed name does not match, or the Virtual Machine has no image build (adopted)", body = ErrorView),
    )
)]
pub async fn rebuild_vm(
    State(state): State<AppState>,
    caller: Caller,
    Path((project, vm)): Path<(Uuid, Uuid)>,
    Json(body): Json<RebuildVmRequest>,
) -> Result<(StatusCode, Json<Accepted>), ApiError> {
    let pool = state.db().pool();
    let member = project_member(pool, &caller, project).await?;
    member.require_write()?;
    let mut tx = pool.begin().await?;
    nephos_store::projects::lock_for_resource_write(&mut tx, project)
        .await
        .map_err(Error::from)?;
    // The row lock makes concurrent rebuilds take turns: the second sees the
    // pending request and is refused.
    let current: Locked = sqlx::query_as(
        "select r.name, r.deleting_at is not null as deleting, \
         v.image_build_id, v.rebuild_build_id is not null as rebuild_pending \
         from resources r join virtual_machines v on v.id = r.id \
         where r.id = $1 and r.project_id = $2 and r.kind = 'vm' for update of r, v",
    )
    .bind(vm)
    .bind(project)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(Error::NotFound)?;
    if body.confirm_name != current.name {
        return Err(ApiError::InvalidSpec(
            "the typed name does not match this Virtual Machine".to_owned(),
            Some("type the Virtual Machine's name exactly to confirm".to_owned()),
        ));
    }
    let Some(from_build) = current.image_build_id else {
        return Err(ApiError::InvalidSpec(
            "this Virtual Machine has no image build to rebuild from".to_owned(),
            Some("adopted Virtual Machines cannot be rebuilt".to_owned()),
        ));
    };
    if current.deleting {
        return Err(Error::Conflict("the Virtual Machine is being deleted").into());
    }
    if current.rebuild_pending {
        return Err(Error::Conflict("a rebuild of this Virtual Machine is already pending").into());
    }
    if restore_in_flight(&mut tx, vm).await? {
        return Err(Error::Conflict(
            "a snapshot restore is still running for this Virtual Machine",
        )
        .into());
    }
    // The old disk is freed at the end, and a snapshot keeps it alive.
    let has_snapshots: bool =
        sqlx::query_scalar("select exists (select 1 from snapshots where vm_id = $1)")
            .bind(vm)
            .fetch_one(&mut *tx)
            .await?;
    if has_snapshots {
        return Err(Error::Conflict("delete the VM's snapshots before a rebuild").into());
    }
    let (to_build, serial) = nephos_store::image_builds::latest_build_for(&mut *tx, from_build)
        .await?
        .ok_or(Error::Conflict(
            "no tested build of this Virtual Machine's image is ready to rebuild from",
        ))?;
    sqlx::query(
        "update virtual_machines set rebuild_build_id = $2, rebuild_requested_at = now(), \
         image_build_id = $2 where id = $1",
    )
    .bind(vm)
    .bind(to_build)
    .execute(&mut *tx)
    .await?;
    let generation: i64 = sqlx::query_scalar(
        "update resources set generation = generation + 1, phase = 'updating', \
         updated_at = now() where id = $1 returning generation",
    )
    .bind(vm)
    .fetch_one(&mut *tx)
    .await?;
    let operation_id: Uuid = sqlx::query_scalar(
        "insert into operations (project_id, resource_id, resource_kind, resource_name, action, \
         actor_id, target_generation, image_build_id) \
         values ($1, $2, 'vm', $3, 'rebuild', $4, $5, $6) returning id",
    )
    .bind(project)
    .bind(vm)
    .bind(&current.name)
    .bind(caller.id())
    .bind(generation)
    .bind(to_build)
    .fetch_one(&mut *tx)
    .await?;
    enqueue_reconcile(&mut tx, vm, operation_id).await?;
    let entry = NewAuditEntry {
        actor_kind: ActorKind::User,
        actor_id: Some(caller.id()),
        actor_name: caller.user.username.clone(),
        project_id: Some(project),
        action: "vm.rebuild".to_owned(),
        target_kind: Some("virtual_machine".to_owned()),
        target_id: Some(vm),
        operation_id: Some(operation_id),
        outcome: Outcome::Ok,
        source_ip: None,
        detail: Some(json!({
            "from_build_id": from_build,
            "to_build_id": to_build,
            "serial": serial,
        })),
    };
    audit::record(&mut *tx, &entry)
        .await
        .map_err(|error| Error::Internal(error.to_string()))?;
    tx.commit().await?;
    Ok((
        StatusCode::ACCEPTED,
        Json(Accepted {
            resource_id: vm,
            operation_id: Some(operation_id),
        }),
    ))
}
