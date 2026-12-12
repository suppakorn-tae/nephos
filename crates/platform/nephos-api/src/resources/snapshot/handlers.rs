//! The snapshot handlers and their database helpers: the `snapshots` row is
//! Nephos's record of a snapshot; the provider crate runs the pve-client
//! calls (STO-05). A take writes the row first (the unique `(vm_id,
//! pve_name)` turns a double take into a `409`) and removes it again when
//! Proxmox refuses, so a retry is clean.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use sqlx::PgPool;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Caller, ErrorView, project_member};

use super::errors::{SnapshotError, provider_error};
use super::{CreateSnapshotRequest, RollbackView, SnapshotView};

/// The Proxmox/`snapshots` name rule: a letter first, then letters, digits,
/// `-` or `_`, 2-40 characters.
fn valid_snapshot_name(name: &str) -> bool {
    let b = name.as_bytes();
    b.len() >= 2
        && b.len() <= 40
        && b[0].is_ascii_alphabetic()
        && b[1..]
            .iter()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
}

/// The VMID of a Virtual Machine of this project; anything else (unknown,
/// another project's, being deleted) is the same `404` (ACC-01).
async fn vm_vmid(pool: &PgPool, project: Uuid, vm: Uuid) -> Result<u32, SnapshotError> {
    let vmid: i32 = sqlx::query_scalar(
        "select v.vmid from virtual_machines v join resources r on r.id = v.id \
         where v.id = $1 and r.project_id = $2 and r.deleting_at is null",
    )
    .bind(vm)
    .bind(project)
    .fetch_optional(pool)
    .await?
    .ok_or(SnapshotError::Gone)?;
    u32::try_from(vmid).map_err(|_| SnapshotError::Gone)
}

/// One `snapshots` row, enough to read or act on a snapshot.
#[derive(sqlx::FromRow)]
struct SnapshotRow {
    id: Uuid,
    vm_id: Uuid,
    pve_name: String,
    description: Option<String>,
    created_by: Option<Uuid>,
    created_at: OffsetDateTime,
}

impl SnapshotRow {
    fn into_view(self) -> SnapshotView {
        SnapshotView {
            id: self.id,
            vm: self.vm_id,
            name: self.pve_name,
            description: self.description,
            created_by: self.created_by,
            created_at: self.created_at,
        }
    }
}

/// The snapshot of this Virtual Machine, `NotFound` for anything else.
async fn snapshot_row(
    pool: &PgPool,
    vm: Uuid,
    snapshot: Uuid,
) -> Result<SnapshotRow, SnapshotError> {
    sqlx::query_as::<_, SnapshotRow>(
        "select id, vm_id, pve_name, description, created_by, created_at \
         from snapshots where id = $1 and vm_id = $2",
    )
    .bind(snapshot)
    .bind(vm)
    .fetch_optional(pool)
    .await?
    .ok_or(SnapshotError::NotFound)
}

/// The unique `(vm_id, pve_name)` violation becomes a `409`; anything else
/// is a database error.
fn name_conflict(error: sqlx::Error) -> SnapshotError {
    if error
        .as_database_error()
        .is_some_and(|db| db.is_unique_violation())
    {
        return SnapshotError::Conflict(
            "this Virtual Machine already has a snapshot with this name",
        );
    }
    error.into()
}

/// Best-effort cleanup of a row whose Proxmox side failed, so a retry is
/// clean; a failure here is logged, never returned over the real error.
async fn remove_snapshot_row(pool: &PgPool, id: Uuid) {
    if let Err(error) = sqlx::query("delete from snapshots where id = $1")
        .bind(id)
        .execute(pool)
        .await
    {
        tracing::warn!(id = %id, error = %error, "could not remove the failed snapshot row");
    }
}

/// `GET /api/projects/{id}/vm/{vm}/snapshots` the snapshots Nephos took of
/// one Virtual Machine (each covers its attached volumes), oldest first.
#[utoipa::path(
    get,
    path = "/api/projects/{id}/vm/{vm}/snapshots",
    tag = "resources",
    params(
        ("id" = Uuid, Path, description = "The project's id"),
        ("vm" = Uuid, Path, description = "The Virtual Machine's id"),
    ),
    responses(
        (status = 200, description = "The snapshots, oldest first", body = Vec<SnapshotView>),
        (status = 401, description = "Not signed in", body = ErrorView),
        (status = 404, description = "Not a member, or no such Virtual Machine in the project", body = ErrorView),
    )
)]
pub async fn list_vm_snapshots(
    State(state): State<AppState>,
    caller: Caller,
    Path((project, vm)): Path<(Uuid, Uuid)>,
) -> Result<Json<Vec<SnapshotView>>, SnapshotError> {
    let pool = state.db().pool();
    // A non-member receives the same 404 as an unknown project (ACC-01).
    project_member(pool, &caller, project).await?;
    vm_vmid(pool, project, vm).await?;
    let rows = sqlx::query_as::<_, SnapshotRow>(
        "select id, vm_id, pve_name, description, created_by, created_at \
         from snapshots where vm_id = $1 order by created_at, pve_name",
    )
    .bind(vm)
    .fetch_all(pool)
    .await?;
    Ok(Json(rows.into_iter().map(SnapshotRow::into_view).collect()))
}

/// `POST /api/projects/{id}/vm/{vm}/snapshots` take a snapshot of one
/// Virtual Machine, with or without its memory state (RAM). Answers `201`
/// once Proxmox finished; the name must be free on this Virtual Machine.
#[utoipa::path(
    post,
    path = "/api/projects/{id}/vm/{vm}/snapshots",
    tag = "resources",
    params(
        ("id" = Uuid, Path, description = "The project's id"),
        ("vm" = Uuid, Path, description = "The Virtual Machine's id"),
    ),
    request_body = CreateSnapshotRequest,
    responses(
        (status = 201, description = "The snapshot; Proxmox finished taking it", body = SnapshotView),
        (status = 401, description = "Not signed in", body = ErrorView),
        (status = 403, description = "Viewers cannot take snapshots", body = ErrorView),
        (status = 404, description = "Not a member, or no such Virtual Machine in the project", body = ErrorView),
        (status = 409, description = "The Virtual Machine already has a snapshot with this name", body = ErrorView),
        (status = 422, description = "The name breaks the Proxmox rule", body = ErrorView),
        (status = 502, description = "Proxmox refused or failed the snapshot", body = ErrorView),
        (status = 503, description = "Proxmox could not be reached, or snapshots are not set up", body = ErrorView),
        (status = 504, description = "The snapshot task is still running on Proxmox", body = ErrorView),
    )
)]
pub async fn create_vm_snapshot(
    State(state): State<AppState>,
    caller: Caller,
    Path((project, vm)): Path<(Uuid, Uuid)>,
    Json(body): Json<CreateSnapshotRequest>,
) -> Result<(StatusCode, Json<SnapshotView>), SnapshotError> {
    let pool = state.db().pool();
    let member = project_member(pool, &caller, project).await?;
    member.require_write()?;
    if !valid_snapshot_name(&body.name) {
        return Err(SnapshotError::Invalid {
            reason: "a snapshot name is 2-40 characters",
            hint: "it starts with a letter, then letters, digits, - or _",
        });
    }
    let vmid = vm_vmid(pool, project, vm).await?;
    // The source resolves before the row exists, so an install without a
    // Proxmox connection never leaves a row behind.
    let source = state.vm_snapshots_source().await?;
    // The row goes in first: the unique (vm_id, pve_name) turns a double
    // take into a 409, and a Proxmox failure below removes the row again.
    let id = Uuid::now_v7();
    let created_at: OffsetDateTime = sqlx::query_scalar(
        "insert into snapshots (id, vm_id, pve_name, description, created_by) \
         values ($1, $2, $3, $4, $5) returning created_at",
    )
    .bind(id)
    .bind(vm)
    .bind(&body.name)
    .bind(&body.description)
    .bind(caller.id())
    .fetch_one(pool)
    .await
    .map_err(name_conflict)?;
    let spec = nephos_prov_vm::SnapshotSpec {
        name: body.name.clone(),
        vmstate: body.vmstate,
        description: body.description.clone(),
    };
    if let Err(error) = source.create_snapshot(vmid, &spec).await {
        remove_snapshot_row(pool, id).await;
        return Err(provider_error(error));
    }
    Ok((
        StatusCode::CREATED,
        Json(SnapshotView {
            id,
            vm,
            name: body.name,
            description: body.description,
            created_by: Some(caller.id()),
            created_at,
        }),
    ))
}

/// `DELETE /api/projects/{id}/vm/{vm}/snapshots/{snapshot}` remove one
/// snapshot; a snapshot already gone in Proxmox is a clean success, so the
/// route is safe to run twice.
#[utoipa::path(
    delete,
    path = "/api/projects/{id}/vm/{vm}/snapshots/{snapshot}",
    tag = "resources",
    params(
        ("id" = Uuid, Path, description = "The project's id"),
        ("vm" = Uuid, Path, description = "The Virtual Machine's id"),
        ("snapshot" = Uuid, Path, description = "The snapshot's id"),
    ),
    responses(
        (status = 204, description = "Deleted; Proxmox no longer holds it", body = ErrorView),
        (status = 401, description = "Not signed in", body = ErrorView),
        (status = 403, description = "Viewers cannot delete snapshots", body = ErrorView),
        (status = 404, description = "Not a member, no such Virtual Machine or snapshot", body = ErrorView),
        (status = 409, description = "The snapshot is in use by a restore", body = ErrorView),
        (status = 502, description = "Proxmox refused or failed the delete", body = ErrorView),
        (status = 503, description = "Proxmox could not be reached, or snapshots are not set up", body = ErrorView),
        (status = 504, description = "The delete task is still running on Proxmox", body = ErrorView),
    )
)]
pub async fn delete_vm_snapshot(
    State(state): State<AppState>,
    caller: Caller,
    Path((project, vm, snapshot)): Path<(Uuid, Uuid, Uuid)>,
) -> Result<StatusCode, SnapshotError> {
    let pool = state.db().pool();
    let member = project_member(pool, &caller, project).await?;
    member.require_write()?;
    let vmid = vm_vmid(pool, project, vm).await?;
    let source = state.vm_snapshots_source().await;
    let mut tx = pool.begin().await?;
    // Serialize with restore admission. Once queued, a restore keeps the
    // snapshot name from being deleted and reused until its clone completes.
    let name: String = sqlx::query_scalar(
        "select pve_name from snapshots where id = $1 and vm_id = $2 for update",
    )
    .bind(snapshot)
    .bind(vm)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(SnapshotError::NotFound)?;
    let in_use: bool = sqlx::query_scalar(
        "select exists (
            select 1 from virtual_machines v join resources r on r.id = v.id
            where v.restore_snapshot_id = $1 and r.phase <> 'error' and not exists (
                select 1 from resource_conditions c where c.resource_id = v.id
                and c.type = 'Cloned' and c.status = 'true'
            )
        )",
    )
    .bind(snapshot)
    .fetch_one(&mut *tx)
    .await?;
    if in_use {
        return Err(SnapshotError::Conflict("this snapshot is being restored"));
    }
    source?
        .delete_snapshot(vmid, &name)
        .await
        .map_err(provider_error)?;
    sqlx::query("delete from snapshots where id = $1")
        .bind(snapshot)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /api/projects/{id}/vm/{vm}/snapshots/{snapshot}/rollback` roll one
/// Virtual Machine back to a snapshot. A running Virtual Machine is stopped
/// first and the answer says so (`stopped_first`, `message`).
#[utoipa::path(
    post,
    path = "/api/projects/{id}/vm/{vm}/snapshots/{snapshot}/rollback",
    tag = "resources",
    params(
        ("id" = Uuid, Path, description = "The project's id"),
        ("vm" = Uuid, Path, description = "The Virtual Machine's id"),
        ("snapshot" = Uuid, Path, description = "The snapshot's id"),
    ),
    responses(
        (status = 200, description = "Rolled back; `stopped_first` says whether the VM was stopped first", body = RollbackView),
        (status = 401, description = "Not signed in", body = ErrorView),
        (status = 403, description = "Viewers cannot roll back", body = ErrorView),
        (status = 404, description = "Not a member, no such Virtual Machine or snapshot", body = ErrorView),
        (status = 409, description = "The Virtual Machine is busy", body = ErrorView),
        (status = 502, description = "Proxmox refused or failed the roll back", body = ErrorView),
        (status = 503, description = "Proxmox could not be reached, or snapshots are not set up", body = ErrorView),
        (status = 504, description = "The roll back task is still running on Proxmox", body = ErrorView),
    )
)]
pub async fn rollback_vm_snapshot(
    State(state): State<AppState>,
    caller: Caller,
    Path((project, vm, snapshot)): Path<(Uuid, Uuid, Uuid)>,
) -> Result<Json<RollbackView>, SnapshotError> {
    let pool = state.db().pool();
    let member = project_member(pool, &caller, project).await?;
    member.require_write()?;
    let vmid = vm_vmid(pool, project, vm).await?;
    let row = snapshot_row(pool, vm, snapshot).await?;
    let source = state.vm_snapshots_source().await?;
    // The provider stops a running Virtual Machine first and says so.
    let outcome = source
        .rollback_snapshot(vmid, &row.pve_name)
        .await
        .map_err(provider_error)?;
    let message = if outcome.stopped_first {
        "The Virtual Machine was running; it was stopped before the roll back."
    } else {
        "The Virtual Machine was rolled back to the snapshot."
    };
    Ok(Json(RollbackView {
        vm,
        snapshot,
        stopped_first: outcome.stopped_first,
        message: message.to_owned(),
    }))
}
