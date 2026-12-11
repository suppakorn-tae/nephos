//! Security check core (IMG-04): the normalised severity model, Debian and
//! RPM version comparison, the Ubuntu security feed parser, the Debian
//! security tracker parser, and the function that says which major issues a
//! build's package list still has. No network, no database.

mod check;
mod debian;
mod model;
mod ubuntu;
mod version;

pub use check::open_major_issues;
pub use debian::{DebianFeedError, parse_debian_feed};
pub use model::{Package, SecurityIssue, Severity, VersionScheme};
pub use ubuntu::{UbuntuFeedError, parse_ubuntu_feed};
pub use version::{cmp_deb, cmp_rpm};
