//! Provider for images: release tracker, security check, download, test boot, templates.
//!
//! The `sources` module owns the admin-editable image sources
//! (`image_sources`), and the `tracker` module reads release indexes and turns
//! new releases into families (`image_releases`).
//!
//! The `builds` module owns the tested template versions (`image_builds`):
//! reading a build, recording its test result, and resolving the build a VM
//! create may use (only a *Full* build, IMG-09). The `testboot` module boots a
//! fresh clone of a build's template, checks cloud-init and the guest agent,
//! labels the build *Full* or *Basic*, and removes the test VM again
//! (IMG-09, issue #40).

pub mod builds;
pub mod sources;
pub mod testboot;
pub mod tracker;

#[cfg(test)]
pub(crate) mod testutil;
