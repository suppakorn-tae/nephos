//! The uncovered-volumes warning (STO-08): a project's block volumes that
//! are not attached to a Virtual Machine are in no backup — `vzdump` backs
//! the Virtual Machines' disks, so only an attached volume is covered. The
//! route is read-only: the list comes from the database, Proxmox is never
//! asked, and nothing is mutated.

use axum::Json;
use axum::extract::{Path, State};
use sqlx::PgPool;
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Caller, ErrorView, project_member};

use super::UncoveredVolumeView;
use super::errors::BackupError;

/// `GET /api/projects/{id}/backups/uncovered-volumes` lists the project's
/// block volumes that no backup covers: a volume is covered only while a
/// Virtual Machine is attached to it, because `vzdump` backs the Virtual
/// Machines' disks; an unattached one is in no Virtual Machine's backup.
///
/// The list reflects the requesting project's own volumes; a non-member
/// receives the same `404` before any work is done (ACC-01).
#[utoipa::path(
    get,
    path = "/api/projects/{id}/backups/uncovered-volumes",
    tag = "resources",
    params(
        ("id" = Uuid, Path, description = "The project's id"),
    ),
    responses(
        (status = 200, description = "The uncovered volumes, by name", body = Vec<UncoveredVolumeView>),
        (status = 401, description = "Not signed in", body = ErrorView),
        (status = 404, description = "Not a member of the project", body = ErrorView),
    )
)]
pub async fn list_uncovered_volumes(
    State(state): State<AppState>,
    caller: Caller,
    Path(project): Path<Uuid>,
) -> Result<Json<Vec<UncoveredVolumeView>>, BackupError> {
    let pool = state.db().pool();
    // A non-member receives the same 404 as an unknown project (ACC-01),
    // before any query runs.
    project_member(pool, &caller, project).await?;
    Ok(Json(uncovered_volumes(pool, project).await?))
}

/// The project's block volumes with no attached Virtual Machine: a null
/// `vm_id` is the unattached state (a volume attached to a Virtual Machine
/// sits in its disks, so `vzdump` covers it). A volume whose attachment is
/// only requested (`desired_vm_id`) but not observed is still uncovered
/// until the attachment lands. Volumes being deleted are not warned about;
/// the order is by name, with the id breaking ties, so it is stable.
async fn uncovered_volumes(
    pool: &PgPool,
    project: Uuid,
) -> Result<Vec<UncoveredVolumeView>, BackupError> {
    let rows: Vec<(Uuid, String, i32)> = sqlx::query_as(
        "select v.id, r.name, v.size_gib \
         from volumes v join resources r on r.id = v.id \
         where r.project_id = $1 and r.deleting_at is null and v.vm_id is null \
         order by r.name, v.id",
    )
    .bind(project)
    .fetch_all(pool)
    .await
    .map_err(BackupError::Sql)?;
    Ok(rows
        .into_iter()
        .map(|(id, name, size_gib)| UncoveredVolumeView { id, name, size_gib })
        .collect())
}

#[cfg(test)]
#[path = "../backup_uncovered_tests.rs"]
mod uncovered_tests;
