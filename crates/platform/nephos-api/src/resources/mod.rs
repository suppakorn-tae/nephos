//! Generic resource API and operations endpoints, driven by the kind registry (issue #21).
//!
//! Mounts `GET /api/kinds`, `GET|POST /api/projects/{id}/{kind}`,
//! `GET|PATCH|DELETE /api/projects/{id}/{kind}/{resource_id}` and
//! `GET /api/operations/{id}`. The kind in the path is checked against the
//! `resource_kinds` table, so adding a kind needs a row and a
//! [`KindSpecStore`], never a route (ARC-06, ARC-11). Writes store the spec,
//! bump the generation, create an operation and answer `202` with its id
//! (VM-03); the operation's steps are readable live (UX-02). Renaming only
//! changes the name column, never the generation, so Proxmox is not touched
//! (PRJ-05).

use axum::Router;
use axum::middleware;
use axum::routing::{get, post};

use crate::AppState;

pub(crate) mod backup;
mod handlers;
mod ip;
mod route;
mod secgroup;
pub(crate) mod snapshot;
mod spec;
mod subnet;
mod subnet_parse;
mod tsnode;
pub(crate) mod vm;
pub(crate) mod vm_addons;
mod volume;
mod vpc;
pub(crate) mod vpc_firewall;
pub(crate) mod vpc_read;

#[cfg(test)]
mod detail_tests;
#[cfg(test)]
mod tests;

pub use handlers::{
    __path_create_resource, __path_delete_resource, __path_get_operation, __path_get_resource,
    __path_list_kinds, __path_list_resources, __path_update_resource,
};
pub use handlers::{
    Accepted, ConditionView, KindView, OperationView, ResourceDetail, ResourceView, StepView,
    WriteResourceRequest,
};
#[allow(unused_imports)] // the handlers are registered in `crate::openapi`
pub use handlers::{
    create_resource, delete_resource, get_operation, get_resource, list_kinds, list_resources,
    update_resource,
};
pub use ip::IpSpecStore;
pub use route::RouteSpecStore;
pub use secgroup::SecgroupSpecStore;
pub use spec::{KindSpecStore, KindSpecs, SpecError};
pub use subnet::SubnetSpecStore;
pub use tsnode::TsnodeSpecStore;
pub use vm::VmSpecStore;
pub use volume::VolumeSpecStore;
pub use vpc::VpcSpecStore;

/// Builds the generic resource sub-router; every route needs a signed-in caller.
pub fn router(state: AppState) -> Router<AppState> {
    Router::new()
        .route(handlers::KINDS_PATH, get(handlers::list_kinds))
        .route(
            handlers::RESOURCES_PATH,
            get(handlers::list_resources).post(handlers::create_resource),
        )
        .route(
            handlers::RESOURCE_PATH,
            get(handlers::get_resource)
                .patch(handlers::update_resource)
                .delete(handlers::delete_resource),
        )
        .route(vm_addons::VM_ADDONS_PATH, get(vm_addons::list_vm_addons))
        .route(
            vm_addons::VM_ADDON_INSTALL_PATH,
            post(vm_addons::install_vm_addons),
        )
        .route(vm::rebuild::VM_REBUILD_PATH, post(vm::rebuild::rebuild_vm))
        .route(vpc_read::LIST_PATH, get(vpc_read::list_vpcs))
        .route(vpc_read::DETAIL_PATH, get(vpc_read::get_vpc))
        .route(handlers::OPERATION_PATH, get(handlers::get_operation))
        .layer(middleware::from_fn_with_state(
            state,
            crate::auth::resolve_caller,
        ))
}
