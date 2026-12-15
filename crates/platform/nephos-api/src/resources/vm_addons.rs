//! Add-ons of a Virtual Machine with their pinned version, status and a
//! newer-version note (ADD-10). `GET /api/projects/{id}/vm/{vm}/addons`
//! answers a signed-in member of the project. The note compares the pinned
//! version with the cached add-on offers; nothing is fetched upstream.
//!
//! `POST /api/projects/{id}/vm/{vm}/addons` installs add-ons on a running
//! Virtual Machine through the QEMU guest agent (ADD-08). Project members
//! only; the new rows carry `delivery = 'agent'` and an engine job runs
//! `install_on_running_vm`. A repeated request while a job for the VM is
//! running reuses the per-VM lease: the job is already queued, so the answer
//! is 202 with that job's id, not an error.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use serde_json::to_value;
use sqlx::FromRow;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Caller, Error, ErrorView, project_member};
use crate::resources::spec::SpecError;
use crate::resources::vm::plan;
use nephos_engine::queue::{NewJob, Queue};
use nephos_prov_addon::install::VmAddonSelection;

/// Path of `GET /api/projects/{id}/vm/{vm}/addons`.
pub const VM_ADDONS_PATH: &str = "/api/projects/{id}/vm/{vm}/addons";

/// Path of `POST /api/projects/{id}/vm/{vm}/addons`.
pub const VM_ADDON_INSTALL_PATH: &str = "/api/projects/{id}/vm/{vm}/addons";

/// One add-on on a Virtual Machine.
#[derive(Debug, Serialize, FromRow, ToSchema)]
pub struct VmAddonView {
    /// The add-on's id.
    pub id: Uuid,
    /// The add-on's catalog name, e.g. `go`.
    pub name: String,
    /// The version pinned at install time.
    pub version: String,
    /// `pending`, `installing`, `installed` or `failed`.
    pub status: String,
    /// The newest cached stable version when it is newer than `version`;
    /// `null` when up to date or when nothing newer is cached.
    #[sqlx(skip)]
    pub newer_version: Option<String>,
}

/// `GET /api/projects/{id}/vm/{vm}/addons` the add-ons of one Virtual
/// Machine, by name, each with a note when a newer version is cached.
#[utoipa::path(
    get,
    path = "/api/projects/{id}/vm/{vm}/addons",
    tag = "addons",
    params(
        ("id" = Uuid, Path, description = "The project's id"),
        ("vm" = Uuid, Path, description = "The Virtual Machine's id"),
    ),
    responses(
        (status = 200, description = "The add-ons, by name", body = Vec<VmAddonView>),
        (status = 401, description = "Not signed in", body = ErrorView),
        (status = 404, description = "Not a member, or no such Virtual Machine in the project", body = ErrorView),
    )
)]
pub async fn list_vm_addons(
    State(state): State<AppState>,
    caller: Caller,
    Path((project, vm)): Path<(Uuid, Uuid)>,
) -> Result<Json<Vec<VmAddonView>>, Error> {
    let pool = state.db().pool();
    // A non-member receives the same 404 as an unknown project (ACC-01).
    project_member(pool, &caller, project).await?;
    let known: bool = sqlx::query_scalar(
        "select exists (select from virtual_machines v join resources r on r.id = v.id \
         where v.id = $1 and r.project_id = $2 and r.deleting_at is null)",
    )
    .bind(vm)
    .bind(project)
    .fetch_one(pool)
    .await?;
    if !known {
        return Err(Error::NotFound);
    }
    let rows = sqlx::query_as::<_, VmAddonView>(
        "select a.id, a.name, va.version, va.status::text as status \
         from vm_addons va join addons a on a.id = va.addon_id \
         where va.vm_id = $1 order by a.name",
    )
    .bind(vm)
    .fetch_all(pool)
    .await?;
    let mut addons = Vec::with_capacity(rows.len());
    for mut view in rows {
        // An unparseable pinned version is never flagged (fail closed).
        if let Ok(installed) = semver::Version::parse(&view.version) {
            view.newer_version = nephos_prov_addon::newer_version(pool, view.id, &installed)
                .await?
                .map(|version| version.to_string());
        }
        addons.push(view);
    }
    Ok(Json(addons))
}

/// One add-on to install on a running Virtual Machine.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct VmAddonInstall {
    /// The add-on's catalog ID.
    pub id: Uuid,
    /// An exact version from the cached list. Omit to use the cached default.
    pub version: Option<String>,
}

/// The body of `POST /api/projects/{id}/vm/{vm}/addons`.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct InstallAddonsRequest {
    /// The add-ons to install.
    pub addons: Vec<VmAddonInstall>,
}

/// The response body of `POST /api/projects/{id}/vm/{vm}/addons`.
#[derive(Debug, Serialize, ToSchema)]
pub struct InstallAddonsView {
    /// The id of the queued add-on install job.
    pub job_id: Uuid,
}

/// `POST /api/projects/{id}/vm/{vm}/addons` installs add-ons on a running
/// Virtual Machine through the QEMU guest agent. Project members only; the
/// new rows carry `delivery = 'agent'` and an engine job runs
/// `install_on_running_vm`. A repeated request while a job for the VM is
/// running reuses the per-VM lease: the job is already queued, so the answer
/// is 202 with that job's id, not an error.
#[utoipa::path(
    post,
    path = "/api/projects/{id}/vm/{vm}/addons",
    tag = "addons",
    params(
        ("id" = Uuid, Path, description = "The project's id"),
        ("vm" = Uuid, Path, description = "The Virtual Machine's id"),
    ),
    request_body = InstallAddonsRequest,
    responses(
        (status = 202, description = "Add-on install accepted; watch the job", body = InstallAddonsView),
        (status = 401, description = "Not signed in", body = ErrorView),
        (status = 404, description = "Not a member, or no such Virtual Machine in the project", body = ErrorView),
        (status = 409, description = "The Virtual Machine is not running", body = ErrorView),
        (status = 422, description = "The add-on selection is refused", body = ErrorView),
    )
)]
pub async fn install_vm_addons(
    State(state): State<AppState>,
    caller: Caller,
    Path((project, vm)): Path<(Uuid, Uuid)>,
    Json(body): Json<InstallAddonsRequest>,
) -> Result<Response, Error> {
    let pool = state.db().pool();
    // A non-member receives the same 404 as an unknown project (ACC-01).
    project_member(pool, &caller, project).await?;
    // The VM must exist in this project.
    let known: bool = sqlx::query_scalar(
        "select exists (select from virtual_machines v join resources r on r.id = v.id \
         where v.id = $1 and r.project_id = $2 and r.deleting_at is null)",
    )
    .bind(vm)
    .bind(project)
    .fetch_one(pool)
    .await?;
    if !known {
        return Err(Error::NotFound);
    }
    // The VM must be running.
    let running: bool =
        sqlx::query_scalar("select power_state = 'running' from virtual_machines where id = $1")
            .bind(vm)
            .fetch_one(pool)
            .await?;
    if !running {
        return Err(Error::Conflict("the Virtual Machine is not running"));
    }
    let image_build_id: Uuid =
        sqlx::query_scalar("select image_build_id from virtual_machines where id = $1")
            .bind(vm)
            .fetch_one(pool)
            .await
            .map_err(|e| match e {
                sqlx::Error::RowNotFound => Error::NotFound,
                e => Error::Internal(e.to_string()),
            })?;
    let selections: Vec<VmAddonSelection> = body
        .addons
        .into_iter()
        .map(|a| VmAddonSelection {
            id: a.id,
            version: a.version,
        })
        .collect();
    if selections.is_empty() {
        return Err(Error::Unprocessable("no add-ons selected".to_owned()));
    }
    let selections_json = to_value(&selections).map_err(|e| Error::Internal(e.to_string()))?;
    let mut tx = pool
        .begin()
        .await
        .map_err(|e| Error::Internal(e.to_string()))?;
    // Lock the VM row so concurrent requests serialize.
    sqlx::query_scalar::<_, Uuid>("select id from virtual_machines where id = $1 for update")
        .bind(vm)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| Error::Internal(e.to_string()))?;
    // If agent delivery rows already exist for this VM, do not insert duplicates.
    let existing: Option<Uuid> = sqlx::query_scalar(
        "select vm_id from vm_addons where vm_id = $1 and delivery = 'agent' limit 1",
    )
    .bind(vm)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| Error::Internal(e.to_string()))?;
    if existing.is_none() {
        // Planner validation: same rules as VM create-time add-ons.
        let addon_plan = plan(&mut tx, image_build_id, Some(selections_json))
            .await
            .map_err(|e| match e {
                SpecError::Invalid { reason, hint } => {
                    Error::Unprocessable(format!("{reason}; {}", hint.as_deref().unwrap_or("")))
                }
                SpecError::Database(e) => Error::Internal(e.to_string()),
                SpecError::Conflict(m) => Error::Conflict(m),
                SpecError::Forbidden => Error::Forbidden,
            })?;
        let addon_plan =
            addon_plan.ok_or_else(|| Error::Unprocessable("no add-ons selected".to_owned()))?;
        addon_plan
            .record_agent_pending(&mut tx, vm)
            .await
            .map_err(|e| match e {
                nephos_prov_addon::install::Error::Database(e) => Error::Internal(e.to_string()),
                other => Error::Unprocessable(other.to_string()),
            })?;
    }
    // Enqueue (or reuse) the add-on install job. The dedupe key is per VM, so
    // a repeated request while a job is running returns the existing job.
    let job_id = Queue::new(pool)
        .enqueue_in(
            &mut tx,
            &NewJob::new(
                nephos_prov_addon::agent_install::JOB_TYPE,
                format!("{}:{}", nephos_prov_addon::agent_install::JOB_TYPE, vm),
            )
            .for_resource(vm),
        )
        .await
        .map_err(|e| Error::Internal(e.to_string()))?
        .id;
    tx.commit()
        .await
        .map_err(|e| Error::Internal(e.to_string()))?;
    Ok((StatusCode::ACCEPTED, Json(InstallAddonsView { job_id })).into_response())
}

#[cfg(test)]
#[path = "vm_addons_tests.rs"]
mod vm_addons_tests;
