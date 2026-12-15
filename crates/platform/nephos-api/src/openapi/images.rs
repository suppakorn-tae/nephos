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
        crate::images::project::list_project_images,
        crate::images::project::get_project_image,
        crate::images::project::import_project_image,
        crate::images::upload::upload_project_image,
        crate::images::copy::copy_project_image,
    ),
    components(schemas(
        crate::images::SourceView,
        crate::images::FamilyView,
        crate::images::BuildView,
        crate::images::project::ProjectImage,
        crate::images::project::ImportProjectImage,
        crate::images::CreateSourceRequest,
        crate::images::UpdateSourceRequest,
        crate::images::copy::CopyImageRequest,
    ))
)]
pub(super) struct ImagesApi;
