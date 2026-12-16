//! The OpenAPI document: the contract `openapi/nephos.json` and the dashboard's client come from.
//!
//! `nephos openapi` prints it; CI fails when the committed copy is stale.
//! A new API adds its handlers and schemas to its domain file in this folder.

use utoipa::{Modify, OpenApi};

mod addons;
mod admin;
mod auth;
mod catalog;
mod connections;
mod health;
mod images;
mod projects;
mod resources;
mod updates;

/// The OpenAPI 3.1 document for the public API.
#[derive(OpenApi)]
#[openapi(
    info(
        title = "Nephos API",
        version = env!("CARGO_PKG_VERSION"),
        description = "The public API the Nephos dashboard and CLI are built on.",
        license(
            name = "PolyForm Shield License 1.0.0",
            url = "https://polyformproject.org/licenses/shield/1.0.0"
        )
    ),
    modifiers(&MergeDomains)
)]
pub struct ApiDoc;

struct MergeDomains;

impl Modify for MergeDomains {
    fn modify(&self, document: &mut utoipa::openapi::OpenApi) {
        document.merge(health::HealthApi::openapi());
        document.merge(auth::AuthApi::openapi());
        document.merge(projects::ProjectsApi::openapi());
        document.merge(images::ImagesApi::openapi());
        document.merge(catalog::CatalogApi::openapi());
        document.merge(addons::AddonsApi::openapi());
        document.merge(resources::ResourcesApi::openapi());
        document.merge(admin::AdminApi::openapi());
        document.merge(connections::ConnectionsApi::openapi());
        document.merge(updates::UpdatesApi::openapi());
    }
}

/// The generated OpenAPI document, ready to serialize.
///
/// ```no_run
/// let json = nephos_api::openapi().to_pretty_json().expect("serialize");
/// println!("{json}");
/// ```
pub fn openapi() -> utoipa::openapi::OpenApi {
    ApiDoc::openapi()
}

#[cfg(test)]
mod tests {
    /// The committed contract matches the code. CI runs the same comparison
    /// through `nephos openapi`; this fails earlier, in `cargo test`.
    #[test]
    fn committed_document_is_current() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../../openapi/nephos.json");
        let committed = std::fs::read_to_string(path).expect("read openapi/nephos.json");
        let generated = super::openapi().to_pretty_json().expect("serialize");
        assert_eq!(
            committed.trim_end(),
            generated.trim_end(),
            "openapi/nephos.json is stale: run `cargo run -q -p nephos -- openapi > openapi/nephos.json` and then `pnpm --dir web gen:api`"
        );
    }
}
