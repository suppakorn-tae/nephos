//! OpenAPI paths and schemas for the add-on catalog.

use crate::catalog::addons;
use utoipa::OpenApi;

#[derive(OpenApi)]
#[openapi(
    paths(addons::list_addons, addons::create_addon, addons::edit_addon),
    components(schemas(
        addons::AddonView,
        addons::CachedVersion,
        addons::CreateAddon,
        addons::EditAddon,
        nephos_core::addon::Manifest,
        nephos_core::addon::Require,
        nephos_core::addon::Scripts,
        nephos_core::addon::Version,
        nephos_core::addon::VersionSource,
    ))
)]
pub(super) struct AddonsApi;
