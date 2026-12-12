//! OpenAPI paths and schemas for resources, VPCs, and consoles.

use utoipa::OpenApi;

#[derive(OpenApi)]
#[openapi(
    paths(
        crate::resources::list_kinds,
        crate::resources::list_resources,
        crate::resources::create_resource,
        crate::resources::get_resource,
        crate::resources::update_resource,
        crate::resources::delete_resource,
        crate::resources::get_operation,
        crate::resources::vpc_read::list_vpcs,
        crate::resources::vpc_read::get_vpc,
        crate::resources::vpc_firewall::get_firewall,
        crate::resources::vpc_firewall::put_firewall,
        crate::vm_metrics::get_vm_metrics,
        crate::vm_guest::get_vm_guest,
        crate::resources::snapshot::list_vm_snapshots,
        crate::resources::snapshot::create_vm_snapshot,
        crate::resources::snapshot::delete_vm_snapshot,
        crate::resources::snapshot::rollback_vm_snapshot,
        crate::console::open_console,
    ),
    components(schemas(
        crate::resources::KindView,
        crate::resources::ResourceView,
        crate::resources::ResourceDetail,
        crate::resources::ConditionView,
        crate::resources::WriteResourceRequest,
        crate::resources::Accepted,
        crate::resources::OperationView,
        crate::resources::StepView,
        crate::resources::vpc_read::VpcView,
        crate::resources::vpc_read::VpcDetailView,
        crate::resources::vpc_read::VpcSubnetView,
        crate::resources::vpc_firewall::VpcFirewallView,
        crate::resources::vpc_firewall::RuleView,
        crate::resources::vpc_firewall::ReplaceFirewallRequest,
        crate::resources::vpc_firewall::ActionView,
        crate::resources::vpc_firewall::ProtocolView,
        crate::vm_metrics::VmMetricsView,
        crate::vm_metrics::MetricPointView,
        crate::vm_guest::VmGuestView,
        crate::vm_guest::GuestAgentState,
        crate::vm_guest::GuestFilesystemView,
        crate::vm_guest::GuestInterfaceView,
        crate::vm_guest::GuestIpAddressView,
        crate::vm_guest::GuestOsView,
        crate::resources::snapshot::SnapshotView,
        crate::resources::snapshot::CreateSnapshotRequest,
        crate::resources::snapshot::RollbackView,
        crate::console::ConsoleKind,
    ))
)]
pub(super) struct ResourcesApi;
