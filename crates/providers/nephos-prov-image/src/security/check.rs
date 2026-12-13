//! Which major security issues a build's package list still has (IMG-04,
//! AD-10): the pure decision function over the package list and the feed's
//! issue list, with no network and no database.

use std::cmp::Ordering;
use std::collections::BTreeSet;

use super::model::{Package, SecurityIssue, Severity, VersionScheme};
use super::version::{cmp_deb, cmp_rpm};

/// The ids of major issues the package list still has: an issue counts when
/// the package is installed, the issue is fixed (`fixed_version` is Some),
/// installed < fixed_version (by `scheme`), and its severity, or its CVSS
/// when the severity is Unknown, is major. Sorted, de-duplicated.
pub fn open_major_issues(
    packages: &[Package],
    issues: &[SecurityIssue],
    scheme: VersionScheme,
) -> Vec<String> {
    open_major_package_issues(packages, issues, scheme)
        .map(|issue| issue.id.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

pub(super) fn open_major_package_issues<'a>(
    packages: &'a [Package],
    issues: &'a [SecurityIssue],
    scheme: VersionScheme,
) -> impl Iterator<Item = &'a SecurityIssue> {
    issues.iter().filter(move |issue| {
        let major = match issue.severity {
            Severity::Unknown => issue
                .cvss
                .is_some_and(|score| Severity::from_cvss(score).is_major()),
            severity => severity.is_major(),
        };
        if !major {
            return false;
        }
        let Some(fixed_version) = issue.fixed_version.as_deref() else {
            return false;
        };
        let Some(package) = packages.iter().find(|p| p.name == issue.package) else {
            return false;
        };
        let installed_vs_fixed = match scheme {
            VersionScheme::Deb => cmp_deb(&package.version, fixed_version),
            VersionScheme::Rpm => cmp_rpm(&package.version, fixed_version),
        };
        installed_vs_fixed == Ordering::Less
    })
}

#[cfg(test)]
mod tests {
    use super::super::model::{Package, SecurityIssue, Severity, VersionScheme};
    use super::open_major_issues;

    fn package(name: &str, version: &str) -> Package {
        Package {
            name: name.to_owned(),
            version: version.to_owned(),
        }
    }

    fn issue(id: &str, package: &str, fixed: Option<&str>, severity: Severity) -> SecurityIssue {
        SecurityIssue {
            id: id.to_owned(),
            package: package.to_owned(),
            fixed_version: fixed.map(str::to_owned),
            severity,
            cvss: None,
        }
    }

    #[test]
    fn installed_older_than_the_fix_and_high_is_listed() {
        let packages = [package("openssl", "3.0.13-0ubuntu3.3")];
        let issues = [issue(
            "USN-7001-1",
            "openssl",
            Some("3.0.13-0ubuntu3.4"),
            Severity::High,
        )];
        assert_eq!(
            open_major_issues(&packages, &issues, VersionScheme::Deb),
            vec!["USN-7001-1".to_owned()]
        );
    }

    #[test]
    fn already_fixed_is_not_listed() {
        let packages = [package("openssl", "3.0.13-0ubuntu3.4")];
        let issues = [issue(
            "USN-7001-1",
            "openssl",
            Some("3.0.13-0ubuntu3.4"),
            Severity::High,
        )];
        assert!(open_major_issues(&packages, &issues, VersionScheme::Deb).is_empty());
    }

    #[test]
    fn not_installed_is_not_listed() {
        let packages = [package("curl", "8.5.0-2ubuntu10.3")];
        let issues = [issue(
            "USN-7001-1",
            "openssl",
            Some("3.0.13-0ubuntu3.4"),
            Severity::Critical,
        )];
        assert!(open_major_issues(&packages, &issues, VersionScheme::Deb).is_empty());
    }

    #[test]
    fn medium_is_not_major() {
        let packages = [package("openssl", "3.0.13-0ubuntu3.3")];
        let issues = [issue(
            "USN-7002-1",
            "openssl",
            Some("3.0.13-0ubuntu3.4"),
            Severity::Medium,
        )];
        assert!(open_major_issues(&packages, &issues, VersionScheme::Deb).is_empty());
    }

    #[test]
    fn unknown_with_major_cvss_is_listed() {
        let packages = [package("openssl", "3.0.13-0ubuntu3.3")];
        let mut issue = issue(
            "CVE-2026-1234",
            "openssl",
            Some("3.0.13-0ubuntu3.4"),
            Severity::Unknown,
        );
        issue.cvss = Some(7.5);
        assert_eq!(
            open_major_issues(&packages, &[issue], VersionScheme::Deb),
            vec!["CVE-2026-1234".to_owned()]
        );
    }

    #[test]
    fn unfixed_issue_is_not_listed() {
        let packages = [package("openssl", "3.0.13-0ubuntu3.3")];
        let issues = [issue("USN-7003-1", "openssl", None, Severity::Critical)];
        assert!(open_major_issues(&packages, &issues, VersionScheme::Deb).is_empty());
    }

    #[test]
    fn duplicates_collapse_and_results_are_sorted() {
        let packages = [package("openssl", "3.0.13-0ubuntu3.3")];
        let high = issue(
            "USN-7001-1",
            "openssl",
            Some("3.0.13-0ubuntu3.4"),
            Severity::High,
        );
        let same_high = issue(
            "USN-7001-1",
            "openssl",
            Some("3.0.13-0ubuntu3.4"),
            Severity::High,
        );
        let critical = issue(
            "USN-7000-2",
            "openssl",
            Some("3.0.13-0ubuntu3.4"),
            Severity::Critical,
        );
        let got = open_major_issues(&packages, &[high, same_high, critical], VersionScheme::Deb);
        assert_eq!(got, vec!["USN-7000-2".to_owned(), "USN-7001-1".to_owned()]);
    }

    #[test]
    fn rpm_scheme_uses_rpm_version_order() {
        let packages = [package("kernel", "5.14.0-570.el9")];
        let issues = [issue(
            "RLSA-2026:1234",
            "kernel",
            Some("5.14.0-570.el9_1"),
            Severity::High,
        )];
        // 570 < 570_1 by rpmvercmp ('_' is a separator, then 1 > end).
        assert_eq!(
            open_major_issues(&packages, &issues, VersionScheme::Rpm),
            vec!["RLSA-2026:1234".to_owned()]
        );
    }
}
