//! Security check core (IMG-04): the normalised severity model, Debian and
//! RPM version comparison, the Ubuntu security feed parser, the Debian
//! security tracker parser, the Rocky Linux errata parser, the upstream
//! build's package manifest parser, and the function that says which major
//! issues a build's package list still has. No network, no database.

mod check;
mod debian;
mod manifest;
mod model;
mod rocky;
mod ubuntu;
mod version;

pub use check::open_major_issues;
pub use debian::{DebianFeedError, parse_debian_feed};
pub use manifest::{
    BuildManifest, ManifestError, parse_debian_manifest, parse_ubuntu_manifest, read_build_manifest,
};
pub use model::{Package, SecurityIssue, Severity, VersionScheme};
pub use rocky::{RockyFeedError, parse_rocky_feed};
pub use ubuntu::{UbuntuFeedError, parse_ubuntu_feed};
pub use version::{cmp_deb, cmp_rpm};
