//! The Ubuntu security feed parser (IMG-03, IMG-04, AD-10): turns a recorded
//! Ubuntu OSV feed into normalised [`SecurityIssue`]s for one release.
//! Parsing only, from the given content: no network, no database.

use serde::Deserialize;

use super::model::{SecurityIssue, Severity};
use super::validation::{deb_package_name, deb_version, token};

/// Why parsing the Ubuntu security feed failed.
#[derive(Debug, thiserror::Error)]
pub enum UbuntuFeedError {
    /// The feed is not the recorded OSV JSON shape: not a JSON array, or a
    /// record missing a required field. The whole feed fails — a malformed
    /// feed never yields a partial list.
    #[error("failed to parse the Ubuntu security feed: {0}")]
    Invalid(#[from] serde_json::Error),
}

/// Parses a recorded Ubuntu security feed into the [`SecurityIssue`]s that
/// apply to one release.
///
/// `content` is the feed as recorded: a JSON array of OSV records, the shape
/// Canonical publishes (`canonical/ubuntu-security-notices`, served through
/// api.osv.dev). `release` is the release as `image_releases.release` states
/// it (`24.04`); an affected entry belongs to the release when its package
/// ecosystem is `Ubuntu:<release>` or `Ubuntu:<release>:<tag>` — Ubuntu Pro
/// and FIPS variants (`Ubuntu:Pro:...`) are other installations and are
/// skipped.
///
/// Each binary package of a matching entry becomes one issue: the package is
/// the binary name of the build's package list, the fixed version the
/// binary's fixed version, and the severity the record's Ubuntu priority
/// (high and critical are major; a missing or unknown priority is
/// [`Severity::Unknown`], which is not major). Ubuntu package versions use
/// Debian order, so hand the result to `open_major_issues` with
/// `VersionScheme::Deb`. Issues keep the feed's order.
pub fn parse_ubuntu_feed(
    content: &str,
    release: &str,
) -> Result<Vec<SecurityIssue>, UbuntuFeedError> {
    let records: Vec<RawRecord> = serde_json::from_str(content)?;
    let mut issues = Vec::new();
    for record in &records {
        let severity = ubuntu_severity(&record.severity);
        for affected in &record.affected {
            if !matches_release(&affected.package.ecosystem, release) {
                continue;
            }
            let binaries = affected
                .ecosystem_specific
                .as_ref()
                .map(|specific| specific.binaries.as_slice())
                .unwrap_or_default();
            if binaries.is_empty() {
                // No binary packages recorded: state the issue against the
                // source package with the ranges' fix rather than drop it.
                issues.push(SecurityIssue {
                    id: record.id.clone(),
                    package: affected.package.name.clone(),
                    fixed_version: fixed_from_ranges(&affected.ranges),
                    severity,
                    cvss: None,
                });
                continue;
            }
            for binary in binaries {
                issues.push(SecurityIssue {
                    id: record.id.clone(),
                    package: binary.binary_name.clone(),
                    fixed_version: binary.binary_version.clone(),
                    severity,
                    cvss: None,
                });
            }
        }
    }
    Ok(issues)
}

/// Validate all OSV entries before filtering by the affected ecosystem.
pub(super) fn valid_advisories(advisories: &serde_json::Value) -> bool {
    let Ok(records) = Vec::<RawRecord>::deserialize(advisories) else {
        return false;
    };
    records
        .iter()
        .all(|record| token(&record.id) && record.affected.iter().all(RawAffected::is_valid))
}

/// Whether an OSV package ecosystem such as `Ubuntu:24.04:LTS` belongs to the
/// release `24.04`. The ecosystem is `Ubuntu:<release>` or
/// `Ubuntu:<release>:<tag>` (the tag is `LTS` on LTS releases and absent
/// otherwise); `Ubuntu:Pro:...` and `Ubuntu:Pro:FIPS-...:...` are Ubuntu Pro
/// and FIPS installations, not the release's standard packages.
fn matches_release(ecosystem: &str, release: &str) -> bool {
    let mut parts = ecosystem.split(':');
    if parts.next() != Some("Ubuntu") {
        return false;
    }
    let rest: Vec<&str> = parts.collect();
    rest.first() == Some(&release) && rest.len() <= 2
}

/// The record's Ubuntu priority as a normalised severity: the first entry of
/// type `Ubuntu`. A missing entry or a priority we do not know maps to
/// [`Severity::Unknown`], which is not major. The feed states CVSS as vector
/// strings, not scores, so no CVSS base score is recorded.
fn ubuntu_severity(entries: &[RawSeverity]) -> Severity {
    entries
        .iter()
        .find(|entry| entry.kind.eq_ignore_ascii_case("ubuntu"))
        .map(|entry| Severity::from_ubuntu(&entry.score))
        .unwrap_or(Severity::Unknown)
}

/// The fixed version an affected entry's ranges state: the last `fixed` event
/// seen (the current fix), when there is one.
fn fixed_from_ranges(ranges: &[RawRange]) -> Option<String> {
    let mut fixed = None;
    for range in ranges {
        for event in &range.events {
            if let Some(value) = &event.fixed {
                fixed = Some(value.clone());
            }
        }
    }
    fixed
}

/// One OSV record as the feed states it; only `id` and `affected` are
/// required, everything else is ignored or optional.
#[derive(Deserialize)]
struct RawRecord {
    id: String,
    affected: Vec<RawAffected>,
    #[serde(default)]
    severity: Vec<RawSeverity>,
}

/// One package/release entry of a record.
#[derive(Deserialize)]
struct RawAffected {
    package: RawPackage,
    #[serde(default)]
    ranges: Vec<RawRange>,
    #[serde(default)]
    ecosystem_specific: Option<RawEcosystemSpecific>,
}

impl RawAffected {
    fn is_valid(&self) -> bool {
        deb_package_name(&self.package.name)
            && token(&self.package.ecosystem)
            && self.ranges.iter().all(|range| {
                range
                    .events
                    .iter()
                    .all(|event| event.fixed.as_deref().is_none_or(deb_version))
            })
            && self.ecosystem_specific.as_ref().is_none_or(|specific| {
                specific.binaries.iter().all(|binary| {
                    deb_package_name(&binary.binary_name)
                        && binary.binary_version.as_deref().is_none_or(deb_version)
                })
            })
    }
}

/// The affected package: its name and its `Ubuntu:<release>[:tag]` ecosystem.
#[derive(Deserialize)]
struct RawPackage {
    name: String,
    ecosystem: String,
}

/// One ECOSYSTEM range of an affected entry.
#[derive(Deserialize)]
struct RawRange {
    #[serde(default)]
    events: Vec<RawEvent>,
}

/// One range event; only `fixed` matters.
#[derive(Deserialize)]
struct RawEvent {
    fixed: Option<String>,
}

/// Ubuntu's per-record extras; the binary packages are what the build's
/// package list is matched against.
#[derive(Deserialize)]
struct RawEcosystemSpecific {
    #[serde(default)]
    binaries: Vec<RawBinary>,
}

/// One fixed binary package; the version is absent when not fixed yet.
#[derive(Deserialize)]
struct RawBinary {
    binary_name: String,
    binary_version: Option<String>,
}

/// One severity entry of a record; `type` `Ubuntu` carries the priority.
#[derive(Deserialize)]
struct RawSeverity {
    #[serde(rename = "type")]
    kind: String,
    score: String,
}

#[cfg(test)]
mod tests {
    use super::{UbuntuFeedError, parse_ubuntu_feed};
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
    fn recorded_feed_yields_the_expected_issues_for_a_release() {
        let issues = parse_ubuntu_feed(&fixture("ubuntu-notices.json"), "24.04").expect("parse");
        assert_eq!(
            view(&issues),
            vec![
                "UBUNTU-CVE-2026-137827|apache2|2.4.58-1ubuntu8.21|High",
                "UBUNTU-CVE-2026-137827|apache2-bin|2.4.58-1ubuntu8.21|High",
                "UBUNTU-CVE-2026-137827|apache2-data|2.4.58-1ubuntu8.21|High",
                "UBUNTU-CVE-2023-5363|libssl3|3.0.10-1ubuntu2.1|Medium",
                "UBUNTU-CVE-2023-5363|openssl|3.0.10-1ubuntu2.1|Medium",
                "USN-6663-3|libssl3t64|3.0.13-0ubuntu3.1|Unknown",
                "USN-6663-3|openssl|3.0.13-0ubuntu3.1|Unknown",
            ]
        );
    }

    #[test]
    fn another_release_gets_its_own_issues_and_pro_entries_are_skipped() {
        let issues = parse_ubuntu_feed(&fixture("ubuntu-notices.json"), "22.04").expect("parse");
        assert_eq!(
            view(&issues),
            vec![
                "UBUNTU-CVE-2026-137827|apache2|2.4.52-1ubuntu4.29|High",
                "UBUNTU-CVE-2026-137827|apache2-bin|2.4.52-1ubuntu4.29|High",
                "UBUNTU-CVE-2023-5363|libssl3|3.0.2-0ubuntu1.12|Medium",
                "UBUNTU-CVE-2023-5363|openssl|3.0.2-0ubuntu1.12|Medium",
            ],
            "the Ubuntu Pro FIPS entry for 22.04 must not leak in"
        );
        // A release the feed knows nothing about is empty, not an error.
        let none = parse_ubuntu_feed(&fixture("ubuntu-notices.json"), "99.04").expect("parse");
        assert!(none.is_empty());
    }

    #[test]
    fn unknown_priorities_are_minor() {
        // USN-6663-3 carries no Ubuntu priority in the recorded feed.
        let issues = parse_ubuntu_feed(&fixture("ubuntu-notices.json"), "24.04").expect("parse");
        let usn = issues
            .iter()
            .find(|i| i.id == "USN-6663-3")
            .expect("USN-6663-3");
        assert_eq!(usn.severity, Severity::Unknown);
        assert!(!usn.severity.is_major(), "an unknown priority is minor");
        // A priority word we do not know is unknown too.
        let feed = r#"[{"id": "USN-1", "severity": [{"type": "Ubuntu", "score": "not yet assigned"}],
            "affected": [{"package": {"name": "curl", "ecosystem": "Ubuntu:24.04:LTS"},
                "ecosystem_specific": {"binaries": [
                    {"binary_name": "curl", "binary_version": "8.5.0-2ubuntu10.4"}]}}]}]"#;
        let issues = parse_ubuntu_feed(feed, "24.04").expect("parse");
        assert_eq!(view(&issues), vec!["USN-1|curl|8.5.0-2ubuntu10.4|Unknown"]);
        assert!(!issues[0].severity.is_major());
    }

    #[test]
    fn malformed_feeds_are_errors_not_partial_lists() {
        // Not JSON at all.
        assert!(matches!(
            parse_ubuntu_feed("not json", "24.04"),
            Err(UbuntuFeedError::Invalid(_))
        ));
        // A JSON object, not the array of records.
        assert!(matches!(
            parse_ubuntu_feed(r#"{"notices": []}"#, "24.04"),
            Err(UbuntuFeedError::Invalid(_))
        ));
        // A valid record followed by a malformed one: the whole feed fails
        // and the valid record's issues are not returned.
        let feed = r#"[{"id": "USN-1", "affected": []}, {"affected": []}]"#;
        assert!(matches!(
            parse_ubuntu_feed(feed, "24.04"),
            Err(UbuntuFeedError::Invalid(_))
        ));
    }

    #[test]
    fn affected_entries_without_binaries_state_the_source_package() {
        let feed = r#"[{"id": "USN-2", "affected": [{"package": {"name": "golang",
            "ecosystem": "Ubuntu:24.04:LTS"}, "ranges": [{"type": "ECOSYSTEM", "events": [
            {"introduced": "0"}, {"fixed": "1.22.2-1ubuntu1"}]}]}]}]"#;
        let issues = parse_ubuntu_feed(feed, "24.04").expect("parse");
        assert_eq!(view(&issues), vec!["USN-2|golang|1.22.2-1ubuntu1|Unknown"]);
    }

    #[test]
    fn parsed_issues_feed_the_major_issue_check() {
        // The point of the feed (IMG-04): a build older than a high/critical
        // fix still has the issue open; medium and unknown issues do not.
        let issues = parse_ubuntu_feed(&fixture("ubuntu-notices.json"), "24.04").expect("parse");
        let packages = vec![
            Package {
                name: "apache2".to_owned(),
                version: "2.4.58-1ubuntu8.20".to_owned(),
            },
            Package {
                name: "openssl".to_owned(),
                version: "3.0.10-1ubuntu2".to_owned(),
            },
        ];
        assert_eq!(
            open_major_issues(&packages, &issues, VersionScheme::Deb),
            vec!["UBUNTU-CVE-2026-137827".to_owned()]
        );
    }
}
