//! Image sources: admin-editable upstream sources, their release track, update
//! rule, offered count and default release (IMG-02, IMG-03).
//!
//! This module owns the `image_sources` table: validation, create, list, get,
//! update and delete. The tracker (`crate::tracker`) reads the enabled
//! sources' release indexes and turns new releases into families.

pub mod model;
pub mod store;

#[cfg(test)]
mod tests;

pub use model::{
    CreateSource, ImageRelease, ImageSourceKind, ImageTrack, Source, UpdateRule, UpdateSource,
};
pub use store::Error;
pub use store::{
    NewRelease, create_release, create_source, delete_source, get_release_by_version, get_source,
    list_releases_for_source, list_sources, set_release_offered, set_source_default_release,
    update_source,
};
