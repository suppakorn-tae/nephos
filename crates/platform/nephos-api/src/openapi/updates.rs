//! OpenAPI paths and schemas for the administrator updates API.

use utoipa::OpenApi;

#[derive(OpenApi)]
#[openapi(
    paths(
        crate::admin_updates::overview,
        crate::admin_updates::check,
        crate::admin_updates::start_run,
        crate::admin_updates::active_run,
        crate::admin_updates::get_run_view,
        crate::admin_updates::retry_run,
        crate::admin_updates::skip_run,
        crate::admin_updates::stop_run,
    ),
    components(schemas(
        crate::admin_updates::UpdatesOverview,
        crate::admin_updates::AgentVersionView,
        crate::admin_updates::ReleaseView,
        crate::admin_updates::CheckView,
        crate::admin_updates::UpdateRunView,
        crate::admin_updates::StartRunRequest,
    ))
)]
pub(super) struct UpdatesApi;
