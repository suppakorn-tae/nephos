//! Images API routes (issue #37).
//!
//! Mounts `GET|POST /api/images/sources`, `GET|PATCH|DELETE
//! /api/images/sources/{id}`, `GET /api/images/sources/{id}/releases`,
//! `GET /api/images/families` and `GET /api/images/builds` on the router.
//! Source administration is restricted to administrators; families and builds
//! are readable by any signed-in caller.

use axum::Router;
use axum::routing::{get, post};

use crate::AppState;
use crate::auth::resolve_caller;

mod builds;
pub(crate) mod copy;
mod families;
mod handlers;
pub(crate) mod project;
pub(crate) mod upload;

#[cfg(test)]
mod tests;

#[derive(Clone)]
pub(crate) struct ImportSettings {
    origin: Option<reqwest::Url>,
    upload_budget: Option<i64>,
    upload_slot: std::sync::Arc<tokio::sync::Semaphore>,
}

impl ImportSettings {
    pub(crate) fn configured() -> Self {
        Self {
            origin: nephos_prov_image::import::configured_origin(),
            upload_budget: std::env::var("NEPHOS_IMAGE_UPLOAD_STAGING_BYTES")
                .ok()
                .and_then(|value| value.parse().ok())
                .filter(|bytes| *bytes > 0),
            upload_slot: std::sync::Arc::new(tokio::sync::Semaphore::new(1)),
        }
    }
}

pub use handlers::{
    __path_create_source, __path_delete_source, __path_get_source, __path_list_source_releases,
    __path_list_sources, __path_update_source,
};
pub use handlers::{CreateSourceRequest, SourceView, UpdateSourceRequest};
pub use handlers::{
    create_source, delete_source, get_source, list_source_releases, list_sources, update_source,
};

pub use builds::{__path_list_builds, BuildView, list_builds};
pub use families::{__path_list_families, FamilyView, list_families};

/// Builds the images sub-router.
///
/// Every route resolves the caller's session (`401` without one). Source
/// administration and shared catalog copies require an administrator.
pub fn router(state: AppState) -> Router<AppState> {
    axum::Router::new()
        .route(
            handlers::SOURCES_PATH,
            get(handlers::list_sources).post(handlers::create_source),
        )
        .route(
            handlers::SOURCE_PATH,
            get(handlers::get_source)
                .patch(handlers::update_source)
                .delete(handlers::delete_source),
        )
        .route(
            handlers::SOURCE_RELEASES_PATH,
            get(handlers::list_source_releases),
        )
        .route(handlers::FAMILIES_PATH, get(families::list_families))
        .route(builds::BUILDS_PATH, get(builds::list_builds))
        .route(
            project::PROJECT_IMAGES,
            get(project::list_project_images).post(project::import_project_image),
        )
        .route(copy::PATH, post(copy::copy_project_image))
        .route(project::PROJECT_IMAGE, get(project::get_project_image))
        .route(
            upload::PROJECT_IMAGE_UPLOAD,
            post(upload::upload_project_image),
        )
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            resolve_caller,
        ))
}
