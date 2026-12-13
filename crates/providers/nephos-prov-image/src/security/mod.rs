//! Security check core (IMG-04): the normalised severity model, Debian and
//! RPM version comparison, the Ubuntu security feed parser, the Debian
//! security tracker parser, the Rocky Linux errata parser, the upstream
//! build's package manifest parser, and the function that says which major
//! issues a build's package list still has. The core has no network and no
//! database.
//!
//! The `pull` module is the daily job that consumes the core (issue #721):
//! it checks each offered `releases_security` release against the feed and,
//! when a newer upstream build's manifest fixes an open major issue, pulls
//! it through the download and test-boot path. The daily job fetches the
//! configured evidence feed and supplies it to the check.

mod check;
mod debian;
mod manifest;
mod model;
pub mod pull;
mod rocky;
mod ubuntu;
mod validation;
mod version;

pub use check::open_major_issues;
pub use debian::{DebianFeedError, parse_debian_feed};
pub use manifest::{
    BuildManifest, ManifestError, parse_debian_manifest, parse_ubuntu_manifest, read_build_manifest,
};
pub use model::{Package, SecurityIssue, Severity, VersionScheme};
pub use pull::{
    CandidateBuild, CandidateImage, Error, PullConfig, PullOutcome, ReleaseCheck,
    SECURITY_PULL_INTERVAL, SecurityPull, run_security_pull,
};
pub use rocky::{RockyFeedError, parse_rocky_feed};
pub use ubuntu::{UbuntuFeedError, parse_ubuntu_feed};
pub use version::{cmp_deb, cmp_rpm};
