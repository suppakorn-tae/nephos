//! OpenAPI paths and schemas for administration.

use utoipa::OpenApi;

#[derive(OpenApi)]
#[openapi(
    paths(
        crate::adoptions::list_candidates,
        crate::adoptions::start,
        crate::adoptions::confirm,
        crate::adoptions::rollback,
        crate::admin_overview::admin_overview,
        crate::admin_overview::admin_project_usage,
        crate::admin_overview::admin_set_project_quota,
        crate::stats::provisioning_stats,
        crate::stats::provisioning_stats_csv,
        crate::admin_quarantine::list_quarantined_vmids,
        crate::admin_quarantine::clear_quarantined_vmid,
        crate::admin_settings::list_settings,
        crate::admin_settings::put_setting,
        crate::backup_job::get_backup_job,
        crate::backup_job::put_backup_job,
        crate::devices::list_devices,
        crate::devices::register_device,
        crate::devices::grant_device_access,
        crate::devices::revoke_device_access,
        crate::drift::list_drift_report,
        crate::auth::shapes::list_shapes,
        crate::auth::shapes::create_shape_or_series,
        crate::auth::shapes::update_shape_or_series,
        crate::auth::shapes::delete_shape_or_series,
        crate::auth::shapes::set_default_shape,
        crate::agents::list_hosts,
        crate::admin_hosts::update_host,
        crate::admin_hosts::exit_priority::set_exit_priority,
        crate::admin_hosts::exit_priority::clear_exit_priority,
        crate::agents::create_token,
        crate::agents::reset_host,
        crate::ip_pools::list_pools,
        crate::ip_pools::create_pool,
        crate::ip_pools::update_pool,
        crate::ip_pools::delete_pool,
    ),
    components(schemas(
        crate::adoptions::CandidateView,
        crate::adoptions::StartAdoption,
        crate::adoptions::AdoptionAccepted,
        crate::admin_overview::OverviewView,
        crate::stats::ProvisioningStat,
        crate::admin_quarantine::QuarantinedVmidView,
        crate::admin_settings::SettingView,
        crate::admin_settings::SettingRequest,
        crate::backup_job::BackupJobView,
        crate::backup_job::BackupJobRequest,
        crate::devices::DeviceView,
        crate::devices::NewDeviceRequest,
        crate::devices::GrantAccessRequest,
        nephos_store::devices::DeviceKind,
        crate::drift::DriftReport,
        crate::drift::DriftFindingView,
        crate::drift::DriftRepairView,
        crate::admin_overview::VmCounts,
        crate::admin_overview::SubnetSlots,
        crate::admin_overview::host::HostCapacityView,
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
        crate::agents::HostAgentView,
        crate::admin_hosts::UpdateHostRequest,
        crate::admin_hosts::SetExitPriorityRequest,
        crate::agents::AgentTokenView,
        crate::ip_pools::IpPoolView,
        crate::ip_pools::CreateIpPoolRequest,
        crate::ip_pools::UpdateIpPoolRequest,
    ))
)]
pub(super) struct AdminApi;

#[cfg(test)]
use super::openapi;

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
}
