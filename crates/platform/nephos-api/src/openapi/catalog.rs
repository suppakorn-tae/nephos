//! OpenAPI paths and schemas for catalog lookups and the address map.

use utoipa::OpenApi;

#[derive(OpenApi)]
#[openapi(
    paths(
        crate::address_map::address_map,
        crate::catalog::list_shapes,
        crate::catalog::list_storage_classes,
        crate::catalog::list_hosts,
        crate::catalog::list_subnets,
    ),
    components(schemas(
        crate::address_map::AddressMapEntry,
        crate::address_map::AddressMapState,
        crate::catalog::StorageClassView,
        crate::catalog::HostView,
        crate::catalog::SubnetView,
    ))
)]
pub(super) struct CatalogApi;
