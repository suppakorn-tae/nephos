//! Project member handlers: list, add, re-role and remove members (PRJ-06, ACC-01).

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use nephos_store::projects as store_projects;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Caller, Error, ProjectRole, project_member};

/// Path of `GET /api/projects/{id}/members`.
pub const LIST_MEMBERS_PATH: &str = "/api/projects/{id}/members";
/// Path of `POST|PATCH|DELETE /api/projects/{id}/members/{user_id}`.
pub const MEMBERS_PATH: &str = "/api/projects/{id}/members/{user_id}";
/// Body of `PATCH /api/projects/{id}/members/{user_id}`.
#[derive(Debug, Deserialize, ToSchema)]
pub struct ChangeMemberRoleRequest {
    /// New role: `owner`, `member` or `viewer`.
    pub role: String,
}

/// A project member as the API returns it.
#[derive(Debug, Serialize, ToSchema)]
pub struct MemberView {
    /// The member's user id.
    pub user_id: Uuid,
    /// The member's username.
    pub username: String,
    /// Their role: `owner`, `member` or `viewer` — the effective role,
    /// i.e. the highest role from any source (manual grant or OIDC group
    /// mapping), not necessarily the manually granted role.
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

/// `GET /api/projects/{id}/members` — list all members of a project.
///
/// Only members of the project may see the list (ACC-01).
#[utoipa::path(
    get,
    path = "/api/projects/{id}/members",
    tag = "projects",
    params(("id" = Uuid, Path, description = "The project's id")),
    responses(
        (status = 200, description = "The project members, each with their effective role: the highest role from any source (manual grant or OIDC group mapping)", body = Vec<MemberView>),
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
        (status = 201, description = "The member was added with a manual grant. The returned role is the member's highest effective role, which may be higher than the manually granted role (for example an OIDC-mapped Owner)", body = MemberView),
        (status = 400, description = "The role is invalid, or the user is already a member (a manual grant already exists; an OIDC-only user without a manual grant may still be added)", body = crate::auth::ErrorView),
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
        (status = 200, description = "The member's manual role was changed. The returned role is the member's highest effective role, which may be higher than the manually granted role", body = MemberView),
        (status = 400, description = "The role is invalid, or the last manual Owner would be demoted", body = crate::auth::ErrorView),
        (status = 401, description = "Not signed in", body = crate::auth::ErrorView),
        (status = 403, description = "Only an owner may change roles", body = crate::auth::ErrorView),
        (status = 404, description = "No manual grant for the user in the project (an OIDC-only user has none to change), or the user or project does not exist", body = crate::auth::ErrorView),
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
        (status = 204, description = "The member's manual grant was removed. Any OIDC group-mapping grant still in effect keeps the user's access"),
        (status = 400, description = "The last manual Owner cannot leave the project", body = crate::auth::ErrorView),
        (status = 401, description = "Not signed in", body = crate::auth::ErrorView),
        (status = 403, description = "Only an owner may remove members", body = crate::auth::ErrorView),
        (status = 404, description = "No manual grant for the user in the project (an OIDC-only user has none to remove), or the user or project does not exist", body = crate::auth::ErrorView),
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
