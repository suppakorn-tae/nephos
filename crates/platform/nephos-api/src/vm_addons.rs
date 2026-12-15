//! Add-ons of a Virtual Machine with their pinned version, status and a
//! newer-version note (ADD-10). `GET /api/projects/{id}/vm/{vm}/addons`
//! answers a signed-in member of the project. The note compares the pinned
//! version with the cached add-on offers; nothing is fetched upstream.

use axum::extract::{Path, State};
use axum::routing::get;
use axum::{Json, Router, middleware};
use serde::Serialize;
use sqlx::FromRow;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Caller, Error, ErrorView, project_member};

/// Path of `GET /api/projects/{id}/vm/{vm}/addons`.
pub const VM_ADDONS_PATH: &str = "/api/projects/{id}/vm/{vm}/addons";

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

/// The add-ons sub-router, with caller resolution ahead of the handler.
pub fn router(state: AppState) -> Router<AppState> {
    Router::new()
        .route(VM_ADDONS_PATH, get(list_vm_addons))
        .layer(middleware::from_fn_with_state(
            state,
            crate::auth::resolve_caller,
        ))
}

#[cfg(test)]
#[path = "vm_addons_tests.rs"]
mod vm_addons_tests;
