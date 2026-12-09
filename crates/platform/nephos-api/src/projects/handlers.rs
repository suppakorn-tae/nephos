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
use nephos_engine::project;
use nephos_engine::queue::Queue;
use nephos_store::projects as store_projects;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Caller, Error, ProjectRole, project_member};

/// Path of `GET|POST /api/projects`.
pub const PROJECTS_PATH: &str = "/api/projects";
/// Path of `GET|PATCH|DELETE /api/projects/{id}`.
pub const PROJECT_PATH: &str = "/api/projects/{id}";
/// Path of `GET /api/projects/{id}/members`.
pub const LIST_MEMBERS_PATH: &str = "/api/projects/{id}/members";
/// Path of `POST|PATCH|DELETE /api/projects/{id}/members/{user_id}`.
pub const MEMBERS_PATH: &str = "/api/projects/{id}/members/{user_id}";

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

/// Body of `PATCH /api/projects/{id}/members/{user_id}`.
#[derive(Debug, Deserialize, ToSchema)]
pub struct ChangeMemberRoleRequest {
    /// New role: `owner`, `member` or `viewer`.
    pub role: String,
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

/// A project member as the API returns it.
#[derive(Debug, Serialize, ToSchema)]
pub struct MemberView {
    /// The member's user id.
    pub user_id: Uuid,
    /// The member's username.
    pub username: String,
    /// Their role: `owner`, `member` or `viewer`.
    pub role: String,
}

impl From<store_projects::MemberView> for MemberView {
    fn from(member: store_projects::MemberView) -> Self {
        Self {
            user_id: member.user_id,
            username: member.username,
            role: member.role,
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

/// Parses a role string, refusing anything that is not `owner`, `member` or
/// `viewer` with `400`.
fn parse_role(role: &str) -> Result<ProjectRole, Error> {
    match role {
        "owner" => Ok(ProjectRole::Owner),
        "member" => Ok(ProjectRole::Member),
        "viewer" => Ok(ProjectRole::Viewer),
        _ => Err(Error::BadRequest(
            "the role must be owner, member or viewer",
        )),
    }
}

/// Fetches one member's view, or `NotFound` when they are not a member.
async fn member_view(
    pool: &sqlx::PgPool,
    project_id: Uuid,
    user_id: Uuid,
) -> Result<MemberView, Error> {
    let members = store_projects::list_members(pool, project_id).await?;
    members
        .into_iter()
        .find(|m| m.user_id == user_id)
        .map(MemberView::from)
        .ok_or(Error::NotFound)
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
        (status = 403, description = "Project creation is restricted to administrators", body = crate::auth::ErrorView),
        (status = 409, description = "The project name is already taken, or the project is being deleted", body = crate::auth::ErrorView)
    )
)]
pub async fn create_project(
    State(state): State<AppState>,
    caller: Caller,
    Json(body): Json<CreateProjectRequest>,
) -> Result<(StatusCode, Json<ProjectView>), Error> {
    let pool = state.db().pool();
    let project =
        store_projects::create_project(pool, &body.name, body.description.as_deref(), caller.id())
            .await?;
    // Seed both default resources and their jobs under the project lock.
    let queue = Queue::new(pool);
    project::create_default_resources(pool, &queue, project.id, OffsetDateTime::now_utc()).await?;
    Ok((StatusCode::CREATED, Json(ProjectView::from(project))))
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

/// `GET /api/projects/{id}/members` — list all members of a project.
///
/// Only members of the project may see the list (ACC-01).
#[utoipa::path(
    get,
    path = "/api/projects/{id}/members",
    tag = "projects",
    params(("id" = Uuid, Path, description = "The project's id")),
    responses(
        (status = 200, description = "The project members", body = Vec<MemberView>),
        (status = 401, description = "Not signed in", body = crate::auth::ErrorView),
        (status = 404, description = "Not a member of the project, or it does not exist", body = crate::auth::ErrorView)
    )
)]
pub async fn list_members(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<Uuid>,
) -> Result<Json<Vec<MemberView>>, Error> {
    let pool = state.db().pool();
    project_member(pool, &caller, id).await?; // 404 unless the caller is a member
    let members = store_projects::list_members(pool, id).await?;
    Ok(Json(members.into_iter().map(MemberView::from).collect()))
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

/// `POST /api/projects/{id}/members/{user_id}` — add a member (`Owner`-only).
#[utoipa::path(
    post,
    path = "/api/projects/{id}/members/{user_id}",
    tag = "projects",
    params(
        ("id" = Uuid, Path, description = "The project's id"),
        ("user_id" = Uuid, Path, description = "The user's id")
    ),
    request_body = ChangeMemberRoleRequest,
    responses(
        (status = 201, description = "The member was added", body = MemberView),
        (status = 400, description = "The role is invalid or the user is already a member", body = crate::auth::ErrorView),
        (status = 401, description = "Not signed in", body = crate::auth::ErrorView),
        (status = 403, description = "Only an owner may add members", body = crate::auth::ErrorView),
        (status = 404, description = "Not a member of the project, or the user or project does not exist", body = crate::auth::ErrorView),
        (status = 409, description = "The project is being deleted", body = crate::auth::ErrorView)
    )
)]
pub async fn add_member(
    State(state): State<AppState>,
    caller: Caller,
    Path((project_id, user_id)): Path<(Uuid, Uuid)>,
    Json(body): Json<ChangeMemberRoleRequest>,
) -> Result<(StatusCode, Json<MemberView>), Error> {
    let pool = state.db().pool();
    let member = project_member(pool, &caller, project_id).await?;
    member.require_owner()?; // member management is Owner-only
    let role = parse_role(&body.role)?;
    store_projects::add_member(pool, project_id, user_id, role.as_str(), caller.id()).await?;
    let view = member_view(pool, project_id, user_id).await?;
    Ok((StatusCode::CREATED, Json(view)))
}

/// `PATCH /api/projects/{id}/members/{user_id}` — change a member's role
/// (`Owner`-only; the last Owner cannot be demoted).
#[utoipa::path(
    patch,
    path = "/api/projects/{id}/members/{user_id}",
    tag = "projects",
    params(
        ("id" = Uuid, Path, description = "The project's id"),
        ("user_id" = Uuid, Path, description = "The user's id")
    ),
    request_body = ChangeMemberRoleRequest,
    responses(
        (status = 200, description = "The member's role was changed", body = MemberView),
        (status = 400, description = "The role is invalid or the last Owner would be demoted", body = crate::auth::ErrorView),
        (status = 401, description = "Not signed in", body = crate::auth::ErrorView),
        (status = 403, description = "Only an owner may change roles", body = crate::auth::ErrorView),
        (status = 404, description = "Not a member of the project, or the user or project does not exist", body = crate::auth::ErrorView),
        (status = 409, description = "The project is being deleted", body = crate::auth::ErrorView)
    )
)]
pub async fn change_member_role(
    State(state): State<AppState>,
    caller: Caller,
    Path((project_id, user_id)): Path<(Uuid, Uuid)>,
    Json(body): Json<ChangeMemberRoleRequest>,
) -> Result<Json<MemberView>, Error> {
    let pool = state.db().pool();
    let member = project_member(pool, &caller, project_id).await?;
    member.require_owner()?; // member management is Owner-only
    let role = parse_role(&body.role)?;
    store_projects::change_member_role(pool, project_id, user_id, role.as_str()).await?;
    let view = member_view(pool, project_id, user_id).await?;
    Ok(Json(view))
}

/// `DELETE /api/projects/{id}/members/{user_id}` — remove a member
/// (`Owner`-only; the last Owner cannot leave).
#[utoipa::path(
    delete,
    path = "/api/projects/{id}/members/{user_id}",
    tag = "projects",
    params(
        ("id" = Uuid, Path, description = "The project's id"),
        ("user_id" = Uuid, Path, description = "The user's id")
    ),
    responses(
        (status = 204, description = "The member was removed"),
        (status = 400, description = "The last Owner cannot leave the project", body = crate::auth::ErrorView),
        (status = 401, description = "Not signed in", body = crate::auth::ErrorView),
        (status = 403, description = "Only an owner may remove members", body = crate::auth::ErrorView),
        (status = 404, description = "Not a member of the project, or the user or project does not exist", body = crate::auth::ErrorView),
        (status = 409, description = "The project is being deleted", body = crate::auth::ErrorView)
    )
)]
pub async fn remove_member(
    State(state): State<AppState>,
    caller: Caller,
    Path((project_id, user_id)): Path<(Uuid, Uuid)>,
) -> Result<StatusCode, Error> {
    let pool = state.db().pool();
    let member = project_member(pool, &caller, project_id).await?;
    member.require_owner()?; // member management is Owner-only
    store_projects::remove_member(pool, project_id, user_id).await?;
    Ok(StatusCode::NO_CONTENT)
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
