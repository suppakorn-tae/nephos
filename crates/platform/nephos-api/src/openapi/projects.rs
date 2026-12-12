//! OpenAPI paths and schemas for projects and project membership.

use utoipa::OpenApi;

#[derive(OpenApi)]
#[openapi(
    paths(
        crate::projects::list_projects,
        crate::projects::create_project,
        crate::projects::get_project,
        crate::projects::usage::get_project_usage,
        crate::projects::list_members,
        crate::projects::update_project,
        crate::projects::delete_project,
        crate::projects::add_member,
        crate::projects::change_member_role,
        crate::projects::remove_member,
        crate::devices::project_devices,
    ),
    components(schemas(
        crate::projects::ProjectView,
        crate::projects::MemberView,
        crate::projects::CreateProjectRequest,
        crate::projects::UpdateProjectRequest,
        crate::projects::ChangeMemberRoleRequest,
    ))
)]
pub(super) struct ProjectsApi;
