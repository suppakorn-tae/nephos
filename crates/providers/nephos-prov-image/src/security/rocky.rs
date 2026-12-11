//! The Rocky Linux errata parser (IMG-03, IMG-04): turns a recorded Rocky
//! errata API feed (`errata.rockylinux.org/api/v2/advisories`) into
//! normalised [`SecurityIssue`]s for one release. Parsing only: no network, no database.

use std::collections::BTreeMap;

use serde::Deserialize;

use super::model::{SecurityIssue, Severity};

/// Why parsing the Rocky Linux errata feed failed; the whole input fails.
#[derive(Debug, thiserror::Error)]
pub enum RockyFeedError {
    /// Not the recorded JSON shape: not an object with an `advisories` array, or an advisory missing a field.
    #[error("failed to parse the Rocky Linux errata feed: {0}")]
    Invalid(#[from] serde_json::Error),
    /// An advisory's `nvras` states a filename that is not an NVRA.
    #[error("the Rocky Linux errata feed states a package that is not an NVRA: {0}")]
    BadPackage(String),
    /// Two NVRA entries of one package disagree on the fixed version.
    #[error(
        "the Rocky Linux errata feed states two fixed versions for {package}: {first} and {second}"
    )]
    ConflictingVersions {
        package: String,
        first: String,
        second: String,
    },
}

/// Parses a recorded Rocky Linux errata feed into the [`SecurityIssue`]s
/// that apply to one release.
///
/// `content` is the recorded feed: the JSON object
/// `errata.rockylinux.org/api/v2/advisories` serves (`{"advisories": [...]}`
/// plus pagination fields), each advisory with its `type`, `severity`,
/// `affectedProducts` and per-product `rpms` (NVRA filenames). `release` is
/// the release's version (`9`); an advisory belongs to the release when one
/// of its affected products is `Rocky Linux <version>` of that release or
/// its major.
///
/// Only security advisories (`TYPE_SECURITY`) become issues, one per binary
/// package of the release's `rpms`: the NVRA's name (one issue per package
/// across architectures; `.src.rpm` entries are skipped — source RPMs are
/// never installed), the NVRA's `version-release` as the fixed version with
/// the epoch dropped (the build's package list states `%{VERSION}-%{RELEASE}`),
/// and [`Severity::from_rocky`] (Important/Critical are major; unknown falls
/// back to the advisory's highest CVSS base score, IMG-04). Hand the result
/// to `open_major_issues` with `VersionScheme::Rpm`.
pub fn parse_rocky_feed(
    content: &str,
    release: &str,
) -> Result<Vec<SecurityIssue>, RockyFeedError> {
    let feed: RawFeed = serde_json::from_str(content)?;
    let mut issues = Vec::new();
    for advisory in &feed.advisories {
        if !advisory.kind.eq_ignore_ascii_case("TYPE_SECURITY") {
            continue;
        }
        let severity = rocky_severity(&advisory.severity);
        // IMG-04: when the distro gives no rating, the highest CVSS base
        // score among the advisory's CVEs is the fallback.
        let cvss = advisory
            .cves
            .iter()
            .filter_map(|cve| {
                cve.cvss3_base_score
                    .as_deref()
                    .and_then(|s| s.parse::<f32>().ok())
            })
            .reduce(f32::max);
        for product in &advisory.affected_products {
            if !matches_release(product, release) {
                continue;
            }
            let Some(rpms) = advisory.rpms.get(product) else {
                continue;
            };
            for (package, fixed_version) in packages_of(&rpms.nvras)? {
                issues.push(SecurityIssue {
                    id: advisory.name.clone(),
                    package,
                    fixed_version: Some(fixed_version),
                    severity,
                    cvss,
                });
            }
        }
    }
    Ok(issues)
}

/// Whether the affected product `Rocky Linux 9` belongs to the release
/// `release`: versions equal, or the release extends the product with a minor (`9.5`).
fn matches_release(product: &str, release: &str) -> bool {
    let Some((_, version)) = product.rsplit_once(' ') else {
        return false;
    };
    !version.is_empty()
        && (version == release
            || release
                .strip_prefix(version)
                .is_some_and(|rest| rest.starts_with('.')))
}

/// The advisory's severity as a normalised severity: the API states it as
/// `SEVERITY_CRITICAL` and friends; the word after the prefix is the Rocky
/// severity ([`Severity::from_rocky`]); an unknown word is [`Severity::Unknown`].
fn rocky_severity(raw: &str) -> Severity {
    let word = raw.trim();
    let (prefix, rest) = word.split_at(word.len().min("SEVERITY_".len()));
    if prefix.eq_ignore_ascii_case("SEVERITY_") {
        Severity::from_rocky(rest)
    } else {
        Severity::from_rocky(word)
    }
}

/// The fixed packages one product's `nvras` state, in first-seen order:
/// each NVRA filename becomes `(package name, version-release)`; source RPMs
/// are skipped; entries that disagree on a version fail the whole feed.
fn packages_of(nvras: &[String]) -> Result<Vec<(String, String)>, RockyFeedError> {
    let mut packages: Vec<(String, String)> = Vec::new();
    for nvra in nvras {
        if nvra.ends_with(".src.rpm") {
            continue;
        }
        let (package, fixed_version) =
            parse_nvra(nvra).ok_or_else(|| RockyFeedError::BadPackage(nvra.clone()))?;
        match packages.iter().find(|(known, _)| *known == package) {
            Some((_, known)) if *known != fixed_version => {
                return Err(RockyFeedError::ConflictingVersions {
                    package,
                    first: known.clone(),
                    second: fixed_version,
                });
            }
            Some(_) => {}
            None => packages.push((package, fixed_version)),
        }
    }
    Ok(packages)
}

/// Splits one NVRA filename — `name-[epoch:]version-release.arch.rpm` —
/// into the package name and the `version-release` the build's package list
/// states, dropping the epoch (the package list has none; `cmp_rpm` reads a
/// missing epoch as 0). `None` when the filename is not an NVRA.
fn parse_nvra(nvra: &str) -> Option<(String, String)> {
    let stem = nvra.strip_suffix(".rpm")?;
    // The architecture is the last dot segment.
    let (base, _arch) = stem.rsplit_once('.')?;
    // `name-[epoch:]version-release`: the release is after the last `-`.
    let (namever, release) = base.rsplit_once('-')?;
    let (name, evr) = namever.rsplit_once('-')?;
    // A numeric prefix before a `:` is the epoch; drop it.
    let epoch = evr
        .split_once(':')
        .filter(|(e, _)| !e.is_empty() && e.bytes().all(|c| c.is_ascii_digit()));
    let version = epoch.map_or(evr, |(_, rest)| rest);
    if name.is_empty() || version.is_empty() || release.is_empty() {
        return None;
    }
    Some((name.to_owned(), format!("{version}-{release}")))
}

/// The feed as recorded: the errata API's response object; only
/// `advisories` is read, the rest (`total`, `lastUpdated`, `page`, `size`) is ignored.
#[derive(Deserialize)]
struct RawFeed {
    advisories: Vec<RawAdvisory>,
}

/// One advisory as the feed states it; only `type`, `name`, `severity`, `affectedProducts`, `rpms` and `cves` are read.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawAdvisory {
    #[serde(rename = "type")]
    kind: String,
    name: String,
    severity: String,
    affected_products: Vec<String>,
    rpms: BTreeMap<String, RawProductRpms>,
    #[serde(default)]
    cves: Vec<RawCve>,
}

/// One affected product's RPMs; only the NVRA filenames are read.
#[derive(Deserialize)]
struct RawProductRpms {
    #[serde(default)]
    nvras: Vec<String>,
}

/// One CVE of an advisory; only its CVSS base score is read (the API states
/// it as a string); an unparseable score is no score.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawCve {
    cvss3_base_score: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::{RockyFeedError, parse_rocky_feed};
    use crate::security::model::{Package, SecurityIssue, Severity, VersionScheme};
    use crate::security::{cmp_rpm, open_major_issues};
    use std::cmp::Ordering;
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
                let fixed = i.fixed_version.as_deref().unwrap_or("-");
                format!("{}|{}|{}|{:?}", i.id, i.package, fixed, i.severity)
            })
            .collect()
    }

    /// One row of the build's package list (`name version`).
    fn pkg(name: &str, version: &str) -> Package {
        Package {
            name: name.into(),
            version: version.into(),
        }
    }

    #[test]
    fn recorded_feed_yields_the_expected_issues_for_a_release() {
        let issues = parse_rocky_feed(&fixture("rocky-errata.json"), "9").expect("parse");
        assert_eq!(
            view(&issues),
            vec![
                "RLSA-2026:113232|httpd|2.4.62-13.el9_9.10|Critical",
                "RLSA-2026:113232|httpd-tools|2.4.62-13.el9_9.10|Critical",
                "RLSA-2026:113232|mod_http2|2.0.26-7.el9_9.2|Critical",
                "RLSA-2026:113232|httpd-filesystem|2.4.62-13.el9_9.10|Critical",
                "RLSA-2026:112866|gdm|40.1-55.el9_9|High",
                "RLSA-2026:112866|gdm-devel|40.1-55.el9_9|High",
                "RLSA-2023:6632|shadow-utils|4.9-17.el9|Low",
                "RLSA-2023:6632|shadow-utils-subid|4.9-17.el9|Low",
            ],
            "one issue per package: the aarch64 duplicate and the .src.rpm entries make no extra issue"
        );
        // Important/Critical are major; Low is not (IMG-04).
        let find = |id: &str| issues.iter().find(|i| i.id == id).expect("issue");
        assert!(find("RLSA-2026:113232").severity.is_major());
        assert!(find("RLSA-2026:112866").severity.is_major());
        assert!(!find("RLSA-2023:6632").severity.is_major());
        // The bug fix advisory (RLBA) is not a security issue; only the security
        // advisory of Rocky Linux 10 counts, and Moderate is not major.
        let ten = parse_rocky_feed(&fixture("rocky-errata.json"), "10").expect("parse");
        assert_eq!(
            view(&ten),
            vec![
                "RLSA-2026:112781|rpm|4.19.1.1-31.el10_3|Medium",
                "RLSA-2026:112781|rpm-libs|4.19.1.1-31.el10_3|Medium",
            ]
        );
    }

    #[test]
    fn another_release_gets_its_own_issues() {
        let eight = parse_rocky_feed(&fixture("rocky-errata.json"), "8").expect("parse");
        assert_eq!(
            view(&eight),
            vec![
                "RLSA-2026:113680|mod_md|2.0.8-8.module+el8.10.0+40369+03c444c1.4|Critical",
                "RLSA-2026:113680|mod_md-debuginfo|2.0.8-8.module+el8.10.0+40369+03c444c1.4|Critical",
            ]
        );
        // A minor-stated release matches the product's major; an unknown release is empty.
        let minor = parse_rocky_feed(&fixture("rocky-errata.json"), "9.5").expect("parse");
        assert_eq!(minor.len(), 8);
        let none = parse_rocky_feed(&fixture("rocky-errata.json"), "99").expect("parse");
        assert!(none.is_empty());
    }

    #[test]
    fn fixed_versions_compare_in_rpm_order() {
        // The feed's epochs are dropped to match the build's package list
        // (`%{VERSION}-%{RELEASE}`): gdm's fixed `1:40.1-55.el9_9` becomes
        // `40.1-55.el9_9` (shadow-utils' `2:4.9-17.el9` -> `4.9-17.el9` is in the view above).
        let issues = parse_rocky_feed(&fixture("rocky-errata.json"), "9").expect("parse");
        let gdm = issues.iter().find(|i| i.package == "gdm").expect("gdm");
        assert_eq!(gdm.fixed_version.as_deref(), Some("40.1-55.el9_9"));
        // The point of the feed (IMG-04): a build older than a Critical or
        // Important fix still has the issue open; the build at the fixed
        // version and the Low advisory's packages never do.
        let older = vec![
            pkg("httpd", "2.4.53-2.el9"),
            pkg("gdm", "40.1-50.el9"),
            pkg("shadow-utils", "4.9-17.el9"),
        ];
        assert_eq!(
            open_major_issues(&older, &issues, VersionScheme::Rpm),
            vec!["RLSA-2026:112866".to_owned(), "RLSA-2026:113232".to_owned()]
        );
        let at_fix = vec![pkg("gdm", "40.1-55.el9_9")];
        assert!(open_major_issues(&at_fix, &issues, VersionScheme::Rpm).is_empty());
        // rpm order, not string order: the numeric segment 13 beats 9, while
        // a plain string compare says the opposite ("1" < "9"). Both are
        // real EL9 kernel versions.
        assert_eq!(
            cmp_rpm("5.14.0-9.23.1.el9", "5.14.0-13.6.1.el9_0"),
            Ordering::Less
        );
        assert!("5.14.0-9.23.1.el9" > "5.14.0-13.6.1.el9_0");
        let kernel_issue = SecurityIssue {
            id: "RLSA-2022:0001".to_owned(),
            package: "kernel".to_owned(),
            fixed_version: Some("5.14.0-13.6.1.el9_0".to_owned()),
            severity: Severity::High,
            cvss: None,
        };
        let build = vec![pkg("kernel", "5.14.0-9.23.1.el9")];
        assert_eq!(
            open_major_issues(&build, &[kernel_issue], VersionScheme::Rpm),
            vec!["RLSA-2022:0001".to_owned()],
            "the older kernel still has the issue; string order would say it does not"
        );
    }

    #[test]
    fn source_rpms_make_no_issue() {
        let feed = r#"{"advisories": [{"type": "TYPE_SECURITY", "name": "RLSA-2026:0004",
            "severity": "SEVERITY_MODERATE", "affectedProducts": ["Rocky Linux 9"],
            "rpms": {"Rocky Linux 9": {"nvras": ["curl-7.76.1-25.el9.src.rpm"]}}}]}"#;
        assert!(parse_rocky_feed(feed, "9").expect("parse").is_empty());
    }

    #[test]
    fn unrated_advisories_fall_back_to_the_cvss_score() {
        // IMG-04: a rating the feed does not give falls back to the highest CVSS
        // base score (>= 7.0 is major); inline content, as the fixture has no unrated advisory.
        let feed = r#"{"advisories": [
            {"type": "TYPE_SECURITY", "name": "RLSA-2026:0001", "severity": "SEVERITY_UNKNOWN",
             "affectedProducts": ["Rocky Linux 9"],
             "rpms": {"Rocky Linux 9": {"nvras": ["kernel-5.14.0-425.el9.x86_64.rpm"]}},
             "cves": [{"cvss3BaseScore": "9.8"}, {"cvss3BaseScore": "4.0"},
                      {"cvss3BaseScore": "not a score"}]}]}"#;
        let issues = parse_rocky_feed(feed, "9").expect("parse");
        assert_eq!(
            issues[0].cvss,
            Some(9.8),
            "the highest parseable CVE base score"
        );
        let build = vec![pkg("kernel", "5.14.0-1.el9")];
        assert_eq!(
            open_major_issues(&build, &issues, VersionScheme::Rpm),
            vec!["RLSA-2026:0001".to_owned()],
            "9.8 is major; no score is not"
        );
    }

    #[test]
    fn malformed_feeds_are_errors_not_partial_lists() {
        // Not JSON; a JSON array, not the response object; no `advisories` array; a missing `severity`.
        for content in [
            "not json",
            "[]",
            r#"{"total": 0}"#,
            r#"{"advisories": [{"type": "TYPE_SECURITY", "name": "RLSA-1",
                "affectedProducts": ["Rocky Linux 9"], "rpms": {}}]}"#,
        ] {
            assert!(matches!(
                parse_rocky_feed(content, "9"),
                Err(RockyFeedError::Invalid(_))
            ));
        }
        // A valid advisory followed by one with an NVRA that is not an NVRA:
        // the whole feed fails and the valid advisory's issues are not returned.
        let feed = r#"{"advisories": [
            {"type": "TYPE_SECURITY", "name": "RLSA-1", "severity": "SEVERITY_LOW", "affectedProducts": ["Rocky Linux 9"],
             "rpms": {"Rocky Linux 9": {"nvras": ["bash-5.0-2.el9.x86_64.rpm"]}}},
            {"type": "TYPE_SECURITY", "name": "RLSA-2", "severity": "SEVERITY_LOW", "affectedProducts": ["Rocky Linux 9"],
             "rpms": {"Rocky Linux 9": {"nvras": ["not an nvra"]}}}]}"#;
        assert!(matches!(
            parse_rocky_feed(feed, "9"),
            Err(RockyFeedError::BadPackage(_))
        ));
        // Two NVRA entries of one package that disagree on the version.
        let feed = r#"{"advisories": [{"type": "TYPE_SECURITY", "name": "RLSA-3", "severity": "SEVERITY_LOW",
            "affectedProducts": ["Rocky Linux 9"], "rpms": {"Rocky Linux 9": {"nvras": [
                "bash-5.0-2.el9.x86_64.rpm", "bash-5.1-1.el9.x86_64.rpm"]}}}]}"#;
        assert!(matches!(
            parse_rocky_feed(feed, "9"),
            Err(RockyFeedError::ConflictingVersions { .. })
        ));
    }
}
