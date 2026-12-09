//! Project and member handlers (PRJ-05, PRJ-06, ACC-01, ACC-05).
//!
//! - `GET|POST /api/projects` — list/create projects.
//! - `GET|PATCH|DELETE /api/projects/{id}` — get, rename, soft-delete a project.
//! - `POST/PATCH/DELETE /api/projects/{id}/members/{user_id}` — add, re-role,
//!   remove a member (Owner-only).
//!
//! A caller must be signed in. Project existence is hidden from non-members
//! (`404`, ACC-01): every project route resolves the caller's role through
//! [`crate::auth::project_member`], which answers `404` to non-members. A
//! `Viewer` is read-only; `Owner`/`Member` may write; member management is
//! `Owner`-only. The creator becomes the project's Owner (PRJ-06).

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use nephos_engine::project;
use nephos_engine::queue::Queue;
use nephos_store::projects as store_projects;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Caller, Error, ErrorView, project_member};

mod members;

pub use members::{
    __path_add_member, __path_change_member_role, __path_list_members, __path_remove_member,
    ChangeMemberRoleRequest, LIST_MEMBERS_PATH, MEMBERS_PATH, MemberView, add_member,
    change_member_role, list_members, remove_member,
};

/// Path of `GET|POST /api/projects`.
pub const PROJECTS_PATH: &str = "/api/projects";
/// Path of `GET|PATCH|DELETE /api/projects/{id}`.
pub const PROJECT_PATH: &str = "/api/projects/{id}";

/// Body of `POST /api/projects`.
#[derive(Debug, Deserialize, ToSchema)]
pub struct CreateProjectRequest {
    /// Project name, following the rule of the `projects` table. When empty,
    /// an Oracle-style name is generated.
    #[serde(default)]
    pub name: String,
    /// Optional description.
    #[serde(default)]
    pub description: Option<String>,
}

/// Body of `PATCH /api/projects/{id}`; only the fields given change.
#[derive(Debug, Deserialize, ToSchema)]
pub struct UpdateProjectRequest {
    /// New name.
    #[serde(default)]
    pub name: Option<String>,
    /// New description.
    #[serde(default)]
    pub description: Option<String>,
}

/// A project as the API returns it.
#[derive(Debug, Serialize, ToSchema)]
pub struct ProjectView {
    /// Permanent id (UUIDv7, AD-09).
    pub id: Uuid,
    /// Unique name.
    pub name: String,
    /// Optional description.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Who created the project (they are its first Owner, PRJ-06).
    pub created_by: Uuid,
    /// When the project was created, in UTC.
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    /// Set when the project has been deleted; its child resources are cascaded
    /// by issue #36.
    #[serde(with = "time::serde::rfc3339::option")]
    pub deleting_at: Option<OffsetDateTime>,
}

impl From<store_projects::Project> for ProjectView {
    fn from(project: store_projects::Project) -> Self {
        Self {
            id: project.id,
            name: project.name,
            description: project.description,
            created_by: project.created_by,
            created_at: project.created_at,
            deleting_at: project.deleting_at,
        }
    }
}

impl From<store_projects::Error> for Error {
    fn from(error: store_projects::Error) -> Self {
        match error {
            store_projects::Error::NotFound => Self::NotFound,
            store_projects::Error::Deleting => Self::Conflict("the project is being deleted"),
            store_projects::Error::InvalidName => {
                Self::BadRequest("the project name breaks the naming rule")
            }
            store_projects::Error::NameTaken(_) => {
                Self::Conflict("the project name is already taken")
            }
            // `create_project` answers this itself (with the limit in the message).
            store_projects::Error::ProjectLimit(_) => Self::Forbidden,
            store_projects::Error::MemberExists(_) => {
                Self::BadRequest("the user is already a member of the project")
            }
            store_projects::Error::LastOwner => {
                Self::BadRequest("the last Owner cannot leave the project")
            }
            store_projects::Error::Sql(e) => Self::Internal(e.to_string()),
        }
    }
}

/// `GET /api/projects` — the projects the caller may see (ACC-01).
///
/// An administrator sees every project; anyone else sees only their own.
#[utoipa::path(
    get,
    path = "/api/projects",
    tag = "projects",
    responses(
        (status = 200, description = "The projects the caller may see", body = Vec<ProjectView>),
        (status = 401, description = "Not signed in", body = crate::auth::ErrorView),
    )
)]
pub async fn list_projects(
    State(state): State<AppState>,
    caller: Caller,
) -> Result<Json<Vec<ProjectView>>, Error> {
    let pool = state.db().pool();
    let projects = if caller.is_admin() {
        store_projects::list_projects(pool).await?
    } else {
        store_projects::list_projects_for_user(pool, caller.id()).await?
    };
    Ok(Json(projects.into_iter().map(ProjectView::from).collect()))
}

/// `POST /api/projects` — create a project; the creator becomes its Owner
/// (PRJ-06). An empty name is replaced with an Oracle-style generated name.
#[utoipa::path(
    post,
    path = "/api/projects",
    tag = "projects",
    request_body = CreateProjectRequest,
    responses(
        (status = 201, description = "The created project", body = ProjectView),
        (status = 400, description = "The request cannot be used", body = crate::auth::ErrorView),
        (status = 401, description = "Not signed in", body = crate::auth::ErrorView),
        (status = 403, description = "Project creation is restricted to administrators, or the caller reached the per-user project limit", body = crate::auth::ErrorView),
        (status = 409, description = "The project name is already taken, or the project is being deleted", body = crate::auth::ErrorView)
    )
)]
pub async fn create_project(
    State(state): State<AppState>,
    caller: Caller,
    Json(body): Json<CreateProjectRequest>,
) -> Result<Response, Error> {
    let pool = state.db().pool();
    // Administrators are not capped; no setting means unlimited.
    let limit = if caller.is_admin() {
        None
    } else {
        nephos_store::max_projects_per_user(pool)
            .await
            .map_err(|e| Error::Internal(e.to_string()))?
    };
    let created = store_projects::create_project(
        pool,
        &body.name,
        body.description.as_deref(),
        caller.id(),
        limit,
    )
    .await;
    let project = match created {
        Err(store_projects::Error::ProjectLimit(n)) => {
            let error =
                format!("you can create at most {n} projects; delete a project or ask an admin");
            return Ok((StatusCode::FORBIDDEN, Json(ErrorView { error })).into_response());
        }
        other => other?,
    };
    // Seed both default resources and their jobs under the project lock.
    let queue = Queue::new(pool);
    project::create_default_resources(pool, &queue, project.id, OffsetDateTime::now_utc()).await?;
    Ok((StatusCode::CREATED, Json(ProjectView::from(project))).into_response())
}

/// `GET /api/projects/{id}` — a project the caller is a member of.
///
/// Non-members receive `404`: the project's existence is hidden (ACC-01).
#[utoipa::path(
    get,
    path = "/api/projects/{id}",
    tag = "projects",
    params(("id" = Uuid, Path, description = "The project's id")),
    responses(
        (status = 200, description = "The project", body = ProjectView),
        (status = 401, description = "Not signed in", body = crate::auth::ErrorView),
        (status = 404, description = "Not a member of the project, or it does not exist", body = crate::auth::ErrorView)
    )
)]
pub async fn get_project(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<Uuid>,
) -> Result<Json<ProjectView>, Error> {
    let pool = state.db().pool();
    project_member(pool, &caller, id).await?; // 404 unless the caller is a member
    let project = store_projects::get_project(pool, id).await?;
    if project.deleting_at.is_some() {
        return Err(Error::NotFound);
    }
    Ok(Json(ProjectView::from(project)))
}

/// `PATCH /api/projects/{id}` — rename and/or re-describe a project.
///
/// `Viewer` is read-only (`403`); `Owner` and `Member` may write.
#[utoipa::path(
    patch,
    path = "/api/projects/{id}",
    tag = "projects",
    params(("id" = Uuid, Path, description = "The project's id")),
    request_body = UpdateProjectRequest,
    responses(
        (status = 200, description = "The updated project", body = ProjectView),
        (status = 400, description = "The request changes nothing or a name is invalid", body = crate::auth::ErrorView),
        (status = 401, description = "Not signed in", body = crate::auth::ErrorView),
        (status = 403, description = "Not allowed to write in the project", body = crate::auth::ErrorView),
        (status = 404, description = "Not a member of the project, or it does not exist", body = crate::auth::ErrorView),
        (status = 409, description = "The project name is already taken, or the project is being deleted", body = crate::auth::ErrorView)
    )
)]
pub async fn update_project(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<Uuid>,
    Json(body): Json<UpdateProjectRequest>,
) -> Result<Json<ProjectView>, Error> {
    let pool = state.db().pool();
    let member = project_member(pool, &caller, id).await?;
    member.require_write()?;
    let project =
        store_projects::update_project(pool, id, body.name.as_deref(), body.description.as_deref())
            .await?;
    Ok(Json(ProjectView::from(project)))
}

/// `DELETE /api/projects/{id}` — mark the project as deleting and tear its
/// resources down through their providers (`Owner`-only).
///
/// Every top-level resource gets a `delete` operation, as with
/// `DELETE /api/projects/{id}/{kind}/{resource_id}`; the engine deletes
/// children first, and a finalize job removes what is left once no resource
/// remains. Idempotent: deleting an already-deleting project succeeds.
#[utoipa::path(
    delete,
    path = "/api/projects/{id}",
    tag = "projects",
    params(("id" = Uuid, Path, description = "The project's id")),
    responses(
        (status = 202, description = "The project is deleting; its resources are being torn down"),
        (status = 401, description = "Not signed in", body = crate::auth::ErrorView),
        (status = 403, description = "Only an owner may delete a project", body = crate::auth::ErrorView),
        (status = 404, description = "Not a member of the project, or it does not exist", body = crate::auth::ErrorView)
    )
)]
pub async fn delete_project(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, Error> {
    let pool = state.db().pool();
    let member = project_member(pool, &caller, id).await?;
    member.require_owner_even_if_deleting()?;
    store_projects::delete_project(pool, id).await?;
    project::request_delete(pool, id, caller.id()).await?;
    Ok(StatusCode::ACCEPTED)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::Error;

    /// Every store error maps to the intended API status.
    #[test]
    fn store_errors_map_to_api_statuses() {
        let cases: Vec<(store_projects::Error, StatusCode)> = vec![
            (store_projects::Error::NotFound, StatusCode::NOT_FOUND),
            (store_projects::Error::InvalidName, StatusCode::BAD_REQUEST),
            (
                store_projects::Error::NameTaken("x".to_owned()),
                StatusCode::CONFLICT,
            ),
            (
                store_projects::Error::MemberExists(Uuid::now_v7()),
                StatusCode::BAD_REQUEST,
            ),
            (store_projects::Error::LastOwner, StatusCode::BAD_REQUEST),
        ];
        for (error, expected) in cases {
            let message = format!("{error:?}");
            assert_eq!(Error::from(error).status(), expected, "{message}");
        }
    }
}
