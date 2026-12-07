//! Projects and members API routes (issue #18).
//!
//! Mounts `GET|POST /api/projects`, `GET|PATCH|DELETE /api/projects/{id}` and
//! `POST|PATCH|DELETE /api/projects/{id}/members/{user_id}` on the router.
//! The caller's session is resolved (every route needs a signed-in caller) and
//! `guard_project_creation` (ACC-05) guards the mutating routes. Authorisation
//! is per-project through [`crate::auth::project_member`]: non-members receive
//! `404`, `Viewer` is read-only, and member management is `Owner`-only.

use axum::Router;
use axum::middleware;
use axum::routing::{get, post};

use crate::AppState;

mod handlers;

#[cfg(test)]
mod tests;

pub use handlers::{
    __path_add_member, __path_change_member_role, __path_create_project, __path_delete_project,
    __path_get_project, __path_list_members, __path_list_projects, __path_remove_member,
    __path_update_project,
};
pub use handlers::{
    ChangeMemberRoleRequest, CreateProjectRequest, MemberView, MembersListView, ProjectView, UpdateProjectRequest,
};
#[allow(unused_imports)] // the handlers are registered in `crate::openapi`
pub use handlers::{
    add_member, change_member_role, create_project, delete_project, get_project, list_members,
    list_projects, remove_member, update_project,
};

/// Builds the projects sub-router.
///
/// `resolve_caller` runs outermost so every project route sees the signed-in
/// caller (or answers `401`). `guard_project_creation` runs inside it and
/// only blocks mutating requests when project creation is admin-only and the
/// caller is not an administrator (ACC-05).
pub fn router(state: AppState) -> Router<AppState> {
    Router::new()
        .route(
            handlers::PROJECTS_PATH,
            get(handlers::list_projects).post(handlers::create_project),
        )
        .route(
            handlers::PROJECT_PATH,
            get(handlers::get_project)
                .patch(handlers::update_project)
                .delete(handlers::delete_project),
        )
        .route(
            handlers::LIST_MEMBERS_PATH,
            get(handlers::list_members),
        )
        .route(
            handlers::MEMBERS_PATH,
            post(handlers::add_member)
                .patch(handlers::change_member_role)
                .delete(handlers::remove_member),
        )
        .layer(middleware::from_fn_with_state(
            state.clone(),
            crate::auth::guard_project_creation,
        ))
        .layer(middleware::from_fn_with_state(
            state,
            crate::auth::resolve_caller,
        ))
}
