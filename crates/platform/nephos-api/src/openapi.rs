//! The OpenAPI document: the contract `openapi/nephos.json` and the dashboard's client come from.
//!
//! `nephos openapi` prints it; CI fails when the committed copy is stale.

use utoipa::OpenApi;

/// The OpenAPI 3.1 document for the public API.
///
/// Later issues add their handlers to `paths(...)`; the schema components
/// they use are collected automatically.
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
    paths(
        crate::health::healthz,
        crate::health::readyz,
        crate::sse::events,
        crate::auth::login,
        crate::auth::logout,
        crate::auth::me,
        crate::auth::change_password,
        crate::auth::list_users,
        crate::auth::create_user,
        crate::auth::update_user,
        crate::auth::reset_password,
        crate::projects::list_projects,
        crate::projects::create_project,
        crate::projects::get_project,
        crate::projects::list_members,
        crate::projects::update_project,
        crate::projects::delete_project,
        crate::projects::add_member,
        crate::projects::change_member_role,
        crate::projects::remove_member,
        crate::auth::oidc::list_providers,
        crate::auth::oidc::create_provider,
        crate::auth::oidc::update_provider,
        crate::auth::oidc::delete_provider,
        crate::auth::oidc::authorize,
        crate::auth::oidc::callback,
        crate::ssh_keys::add_ssh_key,
        crate::ssh_keys::generate_ssh_key,
        crate::ssh_keys::list_ssh_keys,
        crate::ssh_keys::remove_ssh_key,
        crate::profile::update_profile,
        crate::images::list_sources,
        crate::images::create_source,
        crate::images::get_source,
        crate::images::update_source,
        crate::images::delete_source,
        crate::images::list_source_releases,
        crate::images::list_families,
        crate::images::list_builds,
        crate::address_map::address_map,
        crate::admin_overview::admin_overview,
        crate::admin_overview::admin_project_usage,
        crate::admin_overview::admin_set_project_quota,
        crate::admin_settings::list_settings,
        crate::admin_settings::put_setting,
        crate::auth::shapes::list_shapes,
        crate::auth::shapes::create_shape_or_series,
        crate::auth::shapes::update_shape_or_series,
        crate::auth::shapes::delete_shape_or_series,
        crate::auth::shapes::set_default_shape,
        crate::catalog::list_shapes,
        crate::catalog::list_storage_classes,
        crate::catalog::list_hosts,
        crate::catalog::list_subnets,
        crate::resources::list_kinds,
        crate::resources::list_resources,
        crate::resources::create_resource,
        crate::resources::get_resource,
        crate::resources::update_resource,
        crate::resources::delete_resource,
        crate::resources::get_operation,
        crate::resources::vpc_firewall::get_firewall,
        crate::resources::vpc_firewall::put_firewall,
        crate::console::open_console,
        crate::agents::list_hosts,
        crate::agents::create_token,
        crate::agents::reset_host,
        crate::ip_pools::list_pools,
        crate::ip_pools::create_pool,
        crate::ip_pools::update_pool,
        crate::ip_pools::delete_pool,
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
        crate::health::Ready,
        crate::projects::ProjectView,
        crate::projects::MemberView,
        crate::projects::CreateProjectRequest,
        crate::projects::UpdateProjectRequest,
        crate::projects::ChangeMemberRoleRequest,
        crate::auth::oidc::ProviderView,
        crate::ssh_keys::AddSshKeyRequest,
        crate::ssh_keys::GenerateSshKeyResponse,
        crate::ssh_keys::SshKeyView,
        crate::profile::ProfileView,
        crate::profile::UpdateProfileRequest,
        nephos_store::users::ThemeMode,
        crate::images::SourceView,
        crate::images::FamilyView,
        crate::images::BuildView,
        crate::images::CreateSourceRequest,
        crate::images::UpdateSourceRequest,
        crate::address_map::AddressMapEntry,
        crate::address_map::AddressMapState,
        crate::admin_overview::OverviewView,
        crate::admin_settings::SettingView,
        crate::admin_settings::SettingRequest,
        crate::admin_overview::VmCounts,
        crate::admin_overview::SubnetSlots,
        crate::admin_overview::HostCapacityView,
        crate::admin_overview::ProjectUsageView,
        crate::admin_overview::QuotaView,
        crate::admin_overview::SetProjectQuotaRequest,
        crate::auth::shapes::ShapeSeriesView,
        crate::auth::shapes::ShapeView,
        crate::auth::shapes::CreateSeriesRequest,
        crate::auth::shapes::UpdateSeriesRequest,
        crate::auth::shapes::CreateShapeRequest,
        crate::auth::shapes::UpdateShapeRequest,
        crate::auth::shapes::SetDefaultShapeRequest,
        crate::catalog::StorageClassView,
        crate::catalog::HostView,
        crate::catalog::SubnetView,
        crate::resources::KindView,
        crate::resources::ResourceView,
        crate::resources::ResourceDetail,
        crate::resources::ConditionView,
        crate::resources::WriteResourceRequest,
        crate::resources::Accepted,
        crate::resources::OperationView,
        crate::resources::StepView,
        crate::resources::vpc_firewall::VpcFirewallView,
        crate::resources::vpc_firewall::RuleView,
        crate::resources::vpc_firewall::ReplaceFirewallRequest,
        crate::resources::vpc_firewall::ActionView,
        crate::resources::vpc_firewall::ProtocolView,
        crate::console::ConsoleKind,
        crate::agents::HostAgentView,
        crate::agents::AgentTokenView,
        crate::ip_pools::IpPoolView,
        crate::ip_pools::CreateIpPoolRequest,
        crate::ip_pools::UpdateIpPoolRequest,
        crate::connections::ConnectionView,
        crate::connections::ZoneView,
        crate::connections::CreateCloudflareConnectionRequest,
        crate::connections::SetProjectCloudflareZonesRequest,
        crate::connections::tailscale::TailscaleConnectionView,
        crate::connections::tailscale::CreateTailscaleConnectionRequest,
    ))
)]
pub struct ApiDoc;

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
    #[test]
    fn project_quota_request_fields_are_optional_and_response_fields_are_required() {
        let document = serde_json::to_value(super::openapi()).unwrap();
        let schemas = &document["components"]["schemas"];
        let request = &schemas["SetProjectQuotaRequest"];
        let response = &schemas["QuotaView"];
        assert_eq!(
            document["paths"]["/api/admin/projects/{id}/quota"]["put"]["requestBody"]["content"]["application/json"]
                ["schema"]["$ref"],
            "#/components/schemas/SetProjectQuotaRequest"
        );
        assert_eq!(
            schemas["ProjectUsageView"]["properties"]["quota"]["oneOf"][0]["$ref"],
            "#/components/schemas/QuotaView"
        );
        let fields = response["properties"].as_object().unwrap();
        let required = response["required"].as_array().unwrap();
        assert_eq!(fields.len(), 6);
        assert_eq!(required.len(), fields.len());
        for (name, schema) in fields {
            assert!(required.iter().any(|field| field == name.as_str()));
            assert!(
                schema["type"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|t| t == "null")
            );
        }
        assert_eq!(request["properties"], response["properties"]);
        assert!(request.get("required").is_none());
        assert_eq!(request["additionalProperties"], false);
    }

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
