//! The Debian security tracker parser (IMG-03, IMG-04): turns a recorded
//! Debian security tracker (`security-tracker.debian.org/tracker/data/json`)
//! into normalised [`SecurityIssue`]s for one release. Parsing only, from the
//! given content: no network, no database.

use std::collections::BTreeMap;

use serde::Deserialize;

use super::model::{SecurityIssue, Severity};
use super::validation::{deb_package_name, deb_version, token};

type RawTracker = BTreeMap<String, BTreeMap<String, RawRecord>>;

/// Why parsing the Debian security tracker failed.
#[derive(Debug, thiserror::Error)]
pub enum DebianFeedError {
    /// The content is not the recorded tracker JSON shape: not a JSON object
    /// of source packages, or a record missing a required field. The whole
    /// input fails — a malformed tracker never yields a partial list.
    #[error("failed to parse the Debian security tracker: {0}")]
    Invalid(#[from] serde_json::Error),
}

/// Parses a recorded Debian security tracker into the [`SecurityIssue`]s
/// that apply to one release.
///
/// `content` is the tracker as recorded: the JSON object
/// `security-tracker.debian.org/tracker/data/json` serves, keyed by source
/// package name, then by CVE id, then by release. `release` is the release's
/// codename as the tracker keys its releases (`trixie`, `bookworm`); a CVE's
/// entry for another release is ignored, and a CVE with no entry for the
/// release contributes nothing.
///
/// Each CVE becomes one issue: the package is the source package name (the
/// tracker's top-level key), the fixed version the release's `fixed_version`
/// (`None` when the release entry has none — the issue is still open for the
/// release), and the severity the release's urgency via
/// [`Severity::from_debian`] (a missing or `not yet assigned` urgency is
/// [`Severity::Unknown`], which is not major). The tracker states no CVSS
/// score, so `cvss` is `None`. Debian package versions use Debian order, so
/// hand the result to `open_major_issues` with `VersionScheme::Deb`. Issues
/// are in sorted order: package name, then CVE id.
pub fn parse_debian_feed(
    content: &str,
    release: &str,
) -> Result<Vec<SecurityIssue>, DebianFeedError> {
    let packages: RawTracker = serde_json::from_str(content)?;
    let mut issues = Vec::new();
    for (package, cves) in &packages {
        for (cve, record) in cves {
            let Some(entry) = record.releases.get(release) else {
                continue;
            };
            let severity = entry
                .urgency
                .as_deref()
                .map(Severity::from_debian)
                .unwrap_or(Severity::Unknown);
            issues.push(SecurityIssue {
                id: cve.clone(),
                package: package.clone(),
                fixed_version: entry.fixed_version.clone(),
                severity,
                cvss: None,
            });
        }
    }
    Ok(issues)
}

/// Validate all tracker entries before filtering by a target's codename.
pub(super) fn valid_advisories(advisories: &serde_json::Value) -> bool {
    let Ok(packages) = RawTracker::deserialize(advisories) else {
        return false;
    };
    packages.iter().all(|(package, cves)| {
        deb_package_name(package)
            && cves.iter().all(|(id, record)| {
                token(id)
                    && record.releases.iter().all(|(release, entry)| {
                        token(release) && entry.fixed_version.as_deref().is_none_or(deb_version)
                    })
            })
    })
}

/// One CVE's record as the tracker states it; only `releases` is required,
/// the other fields (`description`, `scope`, `debianbug`, ...) are ignored.
#[derive(Deserialize)]
struct RawRecord {
    releases: BTreeMap<String, RawRelease>,
}

/// One release's entry of a CVE. `fixed_version` is absent when the release
/// has no fix yet (the issue stays open for it); `urgency` is absent or
/// `not yet assigned` until the tracker triages it. `status`, `repositories`,
/// `nodsa` and the rest are ignored.
#[derive(Deserialize)]
struct RawRelease {
    #[serde(default)]
    fixed_version: Option<String>,
    #[serde(default)]
    urgency: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::{DebianFeedError, parse_debian_feed};
    use crate::security::model::{Package, SecurityIssue, Severity, VersionScheme};
    use crate::security::open_major_issues;
    use std::path::PathBuf;

    fn fixture(name: &str) -> String {
        let mut path = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        path.push("tests/fixtures");
        path.push(name);
        std::fs::read_to_string(path).expect("read fixture")
    }

    /// The issues as `id|package|fixed version|severity` lines.
    fn view(issues: &[SecurityIssue]) -> Vec<String> {
        issues
            .iter()
            .map(|i| {
                format!(
                    "{}|{}|{}|{:?}",
                    i.id,
                    i.package,
                    i.fixed_version.as_deref().unwrap_or("-"),
                    i.severity
                )
            })
            .collect()
    }

    #[test]
    fn recorded_tracker_yields_the_expected_issues_for_a_release() {
        let issues = parse_debian_feed(&fixture("debian-tracker.json"), "trixie").expect("parse");
        assert_eq!(
            view(&issues),
            vec![
                "CVE-2007-3564|curl|7.16.4-1|Low",
                "CVE-2010-3842|curl|0|Negligible",
                "CVE-2008-0166|openssl|0.9.8g-9|High",
                "CVE-2026-121481|openssl|-|Unknown",
                "CVE-2026-9076|openssl|3.5.6-1~deb13u2|Unknown",
            ],
            "other releases' entries are ignored; address-standardizer has no trixie entry"
        );
    }

    #[test]
    fn another_release_gets_its_own_issues() {
        let issues = parse_debian_feed(&fixture("debian-tracker.json"), "bookworm").expect("parse");
        assert_eq!(
            view(&issues),
            vec![
                "CVE-2007-3564|curl|7.16.4-1|Low",
                "CVE-2010-3842|curl|0|Negligible",
                "CVE-2008-0166|openssl|0.9.8g-9|High",
                "CVE-2026-121481|openssl|-|Unknown",
                "CVE-2026-9076|openssl|3.0.20-1~deb12u2|Unknown",
            ]
        );
        // A release the tracker knows nothing about is empty, not an error.
        let none = parse_debian_feed(&fixture("debian-tracker.json"), "bullseye").expect("parse");
        assert!(none.is_empty());
    }

    #[test]
    fn unimportant_and_low_urgencies_are_minor() {
        let issues = parse_debian_feed(&fixture("debian-tracker.json"), "trixie").expect("parse");
        let unimportant = issues
            .iter()
            .find(|i| i.id == "CVE-2010-3842")
            .expect("CVE-2010-3842");
        assert_eq!(unimportant.severity, Severity::Negligible);
        assert!(!unimportant.severity.is_major(), "unimportant is minor");
        let low = issues
            .iter()
            .find(|i| i.id == "CVE-2007-3564")
            .expect("CVE-2007-3564");
        assert_eq!(low.severity, Severity::Low);
        assert!(!low.severity.is_major(), "low is minor");
        // "not yet assigned" (and a missing urgency) are Unknown, not major.
        let unassigned = issues
            .iter()
            .find(|i| i.id == "CVE-2026-9076")
            .expect("CVE-2026-9076");
        assert_eq!(unassigned.severity, Severity::Unknown);
        assert!(!unassigned.severity.is_major());
    }

    #[test]
    fn entries_without_a_fixed_version_are_open() {
        // CVE-2026-121481 has no fixed_version in any release of the fixture.
        let issues = parse_debian_feed(&fixture("debian-tracker.json"), "trixie").expect("parse");
        let open = issues
            .iter()
            .find(|i| i.id == "CVE-2026-121481")
            .expect("CVE-2026-121481");
        assert_eq!(
            open.fixed_version, None,
            "the tracker states no fixed version: the issue is open"
        );
        // The fixed entries keep their version.
        let fixed = issues
            .iter()
            .find(|i| i.id == "CVE-2008-0166")
            .expect("CVE-2008-0166");
        assert_eq!(fixed.fixed_version.as_deref(), Some("0.9.8g-9"));
    }

    #[test]
    fn malformed_trackers_are_errors_not_partial_lists() {
        // Not JSON at all.
        assert!(matches!(
            parse_debian_feed("not json", "trixie"),
            Err(DebianFeedError::Invalid(_))
        ));
        // A JSON array, not the object of source packages.
        assert!(matches!(
            parse_debian_feed("[]", "trixie"),
            Err(DebianFeedError::Invalid(_))
        ));
        // A record without its `releases` map.
        assert!(matches!(
            parse_debian_feed(r#"{"curl": {"CVE-1": {}}}"#, "trixie"),
            Err(DebianFeedError::Invalid(_))
        ));
        // A valid package followed by a malformed one: the whole input fails
        // and the valid package's issues are not returned.
        let content = r#"{"curl": {"CVE-1": {"releases": {"trixie": {"urgency": "low"}}}},
            "openssl": 5}"#;
        assert!(matches!(
            parse_debian_feed(content, "trixie"),
            Err(DebianFeedError::Invalid(_))
        ));
        // A release entry whose fixed_version is not a string.
        let content = r#"{"curl": {"CVE-1": {"releases": {"trixie": {"fixed_version": 5}}}}}"#;
        assert!(matches!(
            parse_debian_feed(content, "trixie"),
            Err(DebianFeedError::Invalid(_))
        ));
    }

    #[test]
    fn parsed_issues_feed_the_major_issue_check() {
        // The point of the tracker (IMG-04): a build older than a high fix
        // still has the issue open; the unfixed CVE and the minor ones never
        // are, whatever the build's version.
        let issues = parse_debian_feed(&fixture("debian-tracker.json"), "trixie").expect("parse");
        let packages = vec![
            Package {
                name: "openssl".to_owned(),
                version: "0.9.8g-8".to_owned(),
            },
            Package {
                name: "curl".to_owned(),
                version: "7.16.4-1".to_owned(),
            },
        ];
        assert_eq!(
            open_major_issues(&packages, &issues, VersionScheme::Deb),
            vec!["CVE-2008-0166".to_owned()]
        );
    }
}
