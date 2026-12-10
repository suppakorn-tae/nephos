//! OpenAPI paths and schemas for image sources, families, and builds.

use utoipa::OpenApi;

#[derive(OpenApi)]
#[openapi(
    paths(
        crate::images::list_sources,
        crate::images::create_source,
        crate::images::get_source,
        crate::images::update_source,
        crate::images::delete_source,
        crate::images::list_source_releases,
        crate::images::list_families,
        crate::images::list_builds,
    ),
    components(schemas(
        crate::images::SourceView,
        crate::images::FamilyView,
        crate::images::BuildView,
        crate::images::CreateSourceRequest,
        crate::images::UpdateSourceRequest,
    ))
)]
pub(super) struct ImagesApi;
