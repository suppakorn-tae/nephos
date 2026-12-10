//! OpenAPI paths and schemas for health checks and server-sent events.

use utoipa::OpenApi;

#[derive(OpenApi)]
#[openapi(
    paths(crate::health::healthz, crate::health::readyz, crate::sse::events,),
    components(schemas(crate::health::Ready,))
)]
pub(super) struct HealthApi;
