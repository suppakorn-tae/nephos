//! OpenAPI paths and schemas for the add-on catalog.

use crate::catalog::addons;
use utoipa::OpenApi;

#[derive(OpenApi)]
#[openapi(
    paths(
        addons::list_addons,
        addons::create_addon,
        addons::edit_addon,
        crate::resources::vm_addons::list_vm_addons,
        crate::resources::vm_addons::install_vm_addons
    ),
    components(schemas(
        addons::AddonView,
        addons::CachedVersion,
        addons::CreateAddon,
        addons::EditAddon,
        crate::resources::vm_addons::VmAddonView,
        crate::resources::vm_addons::InstallAddonsView,
        crate::resources::vm_addons::VmAddonInstall,
        nephos_core::addon::Manifest,
        nephos_core::addon::Require,
        nephos_core::addon::Scripts,
        nephos_core::addon::Version,
        nephos_core::addon::VersionSource,
    ))
)]
pub(super) struct AddonsApi;
