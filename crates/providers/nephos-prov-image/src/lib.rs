//! Provider for images: release tracker, security check, download, test boot, templates.
//!
//! The `sources` module owns the admin-editable image sources
//! (`image_sources`), and the `tracker` module reads release indexes and turns
//! new releases into families (`image_releases`).

pub mod sources;
pub mod tracker;
