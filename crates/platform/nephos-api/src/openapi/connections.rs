//! OpenAPI paths and schemas for external connections.

use utoipa::OpenApi;

#[derive(OpenApi)]
#[openapi(
    paths(
        crate::connections::list_connections,
        crate::connections::create_connection,
        crate::connections::delete_connection,
        crate::connections::sync_connection,
        crate::connections::set_default_zone,
        crate::connections::set_project_zones,
        crate::connections::tailscale::list_connections,
        crate::connections::tailscale::create_connection,
        crate::connections::tailscale::delete_connection,
    ),
    components(schemas(
        crate::connections::ConnectionView,
        crate::connections::ZoneView,
        crate::connections::CreateCloudflareConnectionRequest,
        crate::connections::SetProjectCloudflareZonesRequest,
        crate::connections::tailscale::TailscaleConnectionView,
        crate::connections::tailscale::CreateTailscaleConnectionRequest,
    ))
)]
pub(super) struct ConnectionsApi;
