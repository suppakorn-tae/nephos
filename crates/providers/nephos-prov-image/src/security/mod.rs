//! Security check core (IMG-04): the normalised severity model, Debian and
//! RPM version comparison, and the function that says which major issues a
//! build's package list still has. No network, no database.

mod check;
mod model;
mod version;

pub use check::open_major_issues;
pub use model::{Package, SecurityIssue, Severity, VersionScheme};
pub use version::{cmp_deb, cmp_rpm};
