//! The OpenAPI document: the contract `openapi/nephos.json` and the dashboard's client come from.
//!
//! `nephos openapi` prints it; CI fails when the committed copy is stale.
//! A new API adds its handlers and schemas to its domain file in this folder.

use utoipa::openapi::security::{
    ApiKey, ApiKeyValue, HttpAuthScheme, HttpBuilder, SecurityRequirement, SecurityScheme,
};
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
            name = "AGPL-3.0-only",
            url = "https://www.gnu.org/licenses/agpl-3.0.html"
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
        declare_authentication(document);
    }
}

fn declare_authentication(document: &mut utoipa::openapi::OpenApi) {
    let components = document.components.get_or_insert_default();
    components.add_security_scheme(
        "sessionCookie",
        // Keep this in sync with auth/session.rs::COOKIE_NAME.
        SecurityScheme::ApiKey(ApiKey::Cookie(ApiKeyValue::new("__Host-nephos"))),
    );
    components.add_security_scheme(
        "bearerToken",
        SecurityScheme::Http(
            HttpBuilder::new()
                .scheme(HttpAuthScheme::Bearer)
                .description(Some(
                    "Create a personal API token in Profile → API tokens. It carries your current permissions.",
                ))
                .build(),
        ),
    );

    let session = SecurityRequirement::new("sessionCookie", [] as [&str; 0]);
    let bearer = SecurityRequirement::new("bearerToken", [] as [&str; 0]);
    document.security = Some(vec![session.clone(), bearer]);

    set_security_for_paths(
        document,
        &[
            crate::auth::LOGIN_PATH,
            crate::auth::totp_login::LOGIN_TOTP_PATH,
            "/api/auth/logout",
            crate::auth::oidc::OIDC_AUTHORIZE_PATH,
            crate::auth::oidc::OIDC_CALLBACK_PATH,
            crate::health::HEALTHZ_PATH,
            crate::health::READYZ_PATH,
        ],
        &[],
    );
    set_security_for_paths(
        document,
        &[
            "/api/auth/password",
            "/api/profile/tokens",
            "/api/profile/tokens/{id}",
            "/api/profile/security/totp",
            "/api/profile/security/totp/enrol",
            "/api/profile/security/totp/confirm",
            "/api/profile/security/totp/disable",
            "/api/admin/users/{id}/totp/reset",
            "/api/admin/adoptions",
            "/api/admin/adoptions/candidates",
            "/api/admin/adoptions/{id}/confirm",
            "/api/admin/adoptions/{id}/rollback",
            crate::console::CONSOLE_PATH,
        ],
        &[session],
    );
}

fn set_security_for_paths(
    document: &mut utoipa::openapi::OpenApi,
    paths: &[&str],
    security: &[SecurityRequirement],
) {
    for path in paths {
        if let Some(item) = document.paths.paths.get_mut(*path) {
            for operation in [
                &mut item.get,
                &mut item.put,
                &mut item.post,
                &mut item.delete,
                &mut item.options,
                &mut item.head,
                &mut item.patch,
                &mut item.trace,
                &mut item.query,
            ]
            .into_iter()
            .flatten()
            .chain(item.additional_operations.values_mut())
            {
                operation.security = Some(security.to_vec());
            }
        }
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
