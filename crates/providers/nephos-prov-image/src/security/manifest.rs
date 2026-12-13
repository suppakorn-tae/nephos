//! The upstream build's package manifest parser (IMG-04): reads the package
//! list a candidate newer build publishes before download, so the daily
//! security check can tell whether the new build fixes an open major issue.
//! Parsing only, from the given content: no network, no database.

use std::collections::BTreeMap;

use serde::Deserialize;

use super::validation::deb_package_name;

/// What an upstream build's package manifest states.
#[derive(Debug, PartialEq)]
pub enum BuildManifest {
    /// The build published a package list: package name → version. Never
    /// empty — a manifest stating no packages fails parsing.
    Packages(BTreeMap<String, String>),
    /// The build publishes no package manifest: the distro publishes none
    /// (Rocky), or this build's manifest is missing. The build's packages
    /// are unknown — downstream must never read this as "fixed": an open
    /// major issue stays open until a manifest proves the fix.
    Unknown,
}

/// Why reading a build's package manifest failed.
#[derive(Debug, thiserror::Error)]
pub enum ManifestError {
    /// The manifest is present but not the distro's published shape: a
    /// malformed line, no packages stated, or a package stated twice with
    /// two versions. The whole manifest fails — never a partial list.
    #[error("failed to parse the build manifest: {0}")]
    Invalid(String),
    /// The Debian manifest is not the recorded image metadata JSON shape.
    #[error("failed to parse the Debian build manifest: {0}")]
    InvalidJson(#[from] serde_json::Error),
}

/// Reads one candidate build's package manifest for `distro`
/// (`ubuntu`, `debian`, `rocky`).
///
/// `content` is the recorded manifest: `None` when the build publishes none
/// — a missing file, or a distro that publishes no package manifest at all.
/// Ubuntu's `*.manifest` (tab-separated `name<TAB>version` lines) and
/// Debian's image metadata JSON (`data.packages`) parse to a package→version
/// map. Rocky publishes no per-image package list — its `*.manifest` files
/// list the ISO's files, not packages — and unknown distros read as
/// [`BuildManifest::Unknown`] whatever the content. A manifest that is
/// present but malformed is an error — never `Unknown`, never a partial
/// list, and never an empty map that downstream could read as "no packages
/// = fixed".
pub fn read_build_manifest(
    distro: &str,
    content: Option<&str>,
) -> Result<BuildManifest, ManifestError> {
    let Some(content) = content else {
        return Ok(BuildManifest::Unknown);
    };
    let packages = match distro {
        "ubuntu" => parse_ubuntu_manifest(content)?,
        "debian" => parse_debian_manifest(content)?,
        _ => return Ok(BuildManifest::Unknown),
    };
    Ok(BuildManifest::Packages(packages))
}

/// Parses a recorded Ubuntu cloud image `*.manifest` into a package→version
/// map. Canonical publishes one next to each image
/// (`cloud-images.ubuntu.com/noble/current/noble-server-cloudimg-amd64.manifest`):
/// one package per line as `dpkg-query -W -f='${Package}\t${Version}\n'`
/// states it, `name<TAB>version`. The `:arch` suffix of a multi-arch name
/// (`bind9-libs:amd64`) is stripped, so the keys match the build's package
/// list (read with `${binary:Package}`). A line that is not
/// `name<TAB>version`, a manifest stating no packages, or a package stated
/// twice with two versions fails the whole manifest, as does an invalid
/// package name or architecture suffix.
pub fn parse_ubuntu_manifest(content: &str) -> Result<BTreeMap<String, String>, ManifestError> {
    let mut packages = BTreeMap::new();
    for (index, text) in content.lines().enumerate() {
        let number = index + 1;
        let Some((name, version)) = text.split_once('\t') else {
            return Err(ManifestError::Invalid(format!(
                "line {number} is not name<TAB>version: {text:?}"
            )));
        };
        let name = match name.split_once(':') {
            Some((base, arch))
                if arch
                    .as_bytes()
                    .first()
                    .is_some_and(u8::is_ascii_alphanumeric)
                    && arch
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-') =>
            {
                base
            }
            Some(_) => {
                return Err(ManifestError::Invalid(
                    "invalid package architecture".into(),
                ));
            }
            None => name,
        };
        insert_package(&mut packages, name, version)?;
    }
    require_packages(packages)
}

/// Parses a recorded Debian cloud image metadata JSON into a package→version
/// map. Debian publishes one next to each image
/// (`cloud.debian.org/images/cloud/trixie/latest/debian-13-generic-amd64.json`):
/// a JSON document whose `items` include the build (`kind` `Build`) carrying
/// `data.packages`, `[{"name": .., "version": ..}]`; the other items (the
/// uploads) carry no package list and are skipped. A document stating no
/// packages at all, or a package stated twice with two versions, fails the
/// whole manifest.
pub fn parse_debian_manifest(content: &str) -> Result<BTreeMap<String, String>, ManifestError> {
    let doc: RawDoc = serde_json::from_str(content)?;
    let mut packages = BTreeMap::new();
    let mut builds = doc.items.into_iter().filter_map(|item| match item {
        RawItem::Build { data } => Some(data),
        RawItem::Other => None,
    });
    let data = builds
        .next()
        .ok_or_else(|| ManifestError::Invalid("no Build item".to_owned()))?;
    if builds.next().is_some() {
        return Err(ManifestError::Invalid("multiple Build items".to_owned()));
    }
    for pkg in data.packages.unwrap_or_default() {
        insert_package(&mut packages, &pkg.name, &pkg.version)?;
    }
    require_packages(packages)
}

/// Inserts one package into the map. A package stated twice with two versions
/// fails the whole manifest; an identical restatement is kept.
fn insert_package(
    packages: &mut BTreeMap<String, String>,
    name: &str,
    version: &str,
) -> Result<(), ManifestError> {
    if !deb_package_name(name) || version.is_empty() {
        return Err(ManifestError::Invalid(format!(
            "package {name:?} has an invalid name or is missing its version"
        )));
    }
    if let Some(existing) = packages.get(name) {
        if existing != version {
            return Err(ManifestError::Invalid(format!(
                "package {name} is stated twice, with versions {existing} and {version}"
            )));
        }
        return Ok(());
    }
    packages.insert(name.to_owned(), version.to_owned());
    Ok(())
}

/// The map after parsing; a manifest stating no packages fails rather than
/// yield an empty map downstream could read as "no packages = fixed".
fn require_packages(
    packages: BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>, ManifestError> {
    if packages.is_empty() {
        return Err(ManifestError::Invalid(
            "the manifest states no packages".to_owned(),
        ));
    }
    Ok(packages)
}

/// The Debian manifest as the image metadata states it; only `items` is
/// required, the rest (`apiVersion`, `kind`, ...) is ignored.
#[derive(Deserialize)]
struct RawDoc {
    items: Vec<RawItem>,
}

/// One item of the document; only the build item carries a package list.
#[derive(Deserialize)]
#[serde(tag = "kind")]
enum RawItem {
    Build {
        data: RawData,
    },
    #[serde(other)]
    Other,
}

/// An item's data; `packages` is present only on the build item.
#[derive(Deserialize)]
struct RawData {
    packages: Option<Vec<RawPackage>>,
}

/// One package of the build's list.
#[derive(Deserialize)]
struct RawPackage {
    name: String,
    version: String,
}

#[cfg(test)]
mod tests {
    use super::{
        BuildManifest, ManifestError, parse_debian_manifest, parse_ubuntu_manifest,
        read_build_manifest,
    };
    use crate::security::model::{Package, SecurityIssue, Severity, VersionScheme};
    use crate::security::open_major_issues;
    use std::path::PathBuf;

    fn fixture(name: &str) -> String {
        let mut path = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        path.push("tests/fixtures");
        path.push(name);
        std::fs::read_to_string(path).expect("read fixture")
    }

    #[test]
    fn the_ubuntu_manifest_fixture_parses_to_the_package_map() {
        let packages = parse_ubuntu_manifest(&fixture("ubuntu-manifest.txt")).expect("parse");
        assert_eq!(packages.len(), 31);
        assert_eq!(
            packages.get("adduser").map(String::as_str),
            Some("3.137ubuntu1")
        );
        // The `:amd64` suffix is stripped; epochs, `~` and `+really` stay.
        assert_eq!(
            packages.get("bind9-libs").map(String::as_str),
            Some("1:9.18.39-0ubuntu0.24.04.8")
        );
        assert!(!packages.contains_key("bind9-libs:amd64"));
        assert_eq!(
            packages.get("ca-certificates").map(String::as_str),
            Some("20260601~24.04.1")
        );
        assert_eq!(
            packages.get("apparmor").map(String::as_str),
            Some("4.0.1really4.0.1-0ubuntu0.24.04.9")
        );
        assert_eq!(
            packages.get("openssl").map(String::as_str),
            Some("3.0.13-0ubuntu3.16")
        );
    }

    #[test]
    fn the_debian_manifest_fixture_parses_to_the_package_map() {
        let packages = parse_debian_manifest(&fixture("debian-manifest.json")).expect("parse");
        assert_eq!(packages.len(), 8);
        assert_eq!(packages.get("adduser").map(String::as_str), Some("3.152"));
        assert_eq!(
            packages.get("base-files").map(String::as_str),
            Some("13.8+deb13u8")
        );
        assert_eq!(
            packages.get("bash").map(String::as_str),
            Some("5.2.37-2+b10")
        );
        // The upload item carries no package list and contributes nothing.
        assert!(!packages.contains_key("ref"));
    }

    #[test]
    fn missing_manifests_are_unknown_never_fixed() {
        // The Done-when: no manifest, no "fixed" — every distro, missing or
        // unpublished, reads as Unknown, and Unknown carries no package list
        // at all (it is not an empty `Packages` the check could read as
        // "no packages = fixed").
        for distro in ["ubuntu", "debian", "rocky", "alpine"] {
            let got =
                read_build_manifest(distro, None).expect("a missing manifest is not an error");
            assert_eq!(got, BuildManifest::Unknown, "{distro} with no manifest");
        }
        // Rocky publishes no per-image package list — its `*.manifest` files
        // list the ISO's files — so it reads as unknown whatever the content.
        let got = read_build_manifest("rocky", Some("kernel 5.14.0-570.el9")).expect("parse");
        assert_eq!(got, BuildManifest::Unknown);
        assert!(matches!(
            read_build_manifest("ubuntu", None),
            Ok(BuildManifest::Unknown)
        ));
    }

    #[test]
    fn malformed_ubuntu_manifests_fail_whole_never_partial() {
        // A line without the tab: not the published shape.
        assert!(matches!(
            parse_ubuntu_manifest("adduser 3.137ubuntu1"),
            Err(ManifestError::Invalid(_))
        ));
        // An empty name or version.
        assert!(matches!(
            parse_ubuntu_manifest("\t3.137ubuntu1"),
            Err(ManifestError::Invalid(_))
        ));
        // A valid line followed by a conflicting restatement of a package:
        // the whole manifest fails, the valid line's package is not returned.
        let conflict = "adduser\t3.137ubuntu1\nbash\t5.2.21-2ubuntu4\nadduser\t3.118\n";
        assert!(matches!(
            parse_ubuntu_manifest(conflict),
            Err(ManifestError::Invalid(_))
        ));
        // An identical restatement is not a conflict.
        let same = "adduser\t3.137ubuntu1\nadduser\t3.137ubuntu1\n";
        assert!(parse_ubuntu_manifest(same).is_ok());
        // A manifest stating no packages fails rather than yield an empty map.
        assert!(matches!(
            parse_ubuntu_manifest(""),
            Err(ManifestError::Invalid(_))
        ));
    }

    #[test]
    fn malformed_debian_manifests_fail_whole_never_partial() {
        // Not the recorded JSON shape.
        assert!(matches!(
            parse_debian_manifest("not json"),
            Err(ManifestError::InvalidJson(_))
        ));
        // An item without its `data`.
        assert!(matches!(
            parse_debian_manifest(r#"{"items": [{}]}"#),
            Err(ManifestError::InvalidJson(_))
        ));
        // A document stating no packages at all fails rather than yield an
        // empty map.
        assert!(matches!(
            parse_debian_manifest(r#"{"items": []}"#),
            Err(ManifestError::Invalid(_))
        ));
        assert!(matches!(
            parse_debian_manifest(r#"{"items": [{"kind": "Build", "data": {}}]}"#),
            Err(ManifestError::Invalid(_))
        ));
        // A package stated twice with two versions: the whole manifest fails.
        let conflict = r#"{"items": [{"kind": "Build", "data": {"packages": [
            {"name": "adduser", "version": "3.152"},
            {"name": "adduser", "version": "3.14"}]}}]}"#;
        assert!(matches!(
            parse_debian_manifest(conflict),
            Err(ManifestError::Invalid(_))
        ));
    }

    #[test]
    fn the_manifest_map_carries_the_evidence_the_check_needs() {
        // The point of the manifest (IMG-04, #721): the candidate build's
        // package list is the evidence that lets the check call an issue
        // fixed. The build at the manifest's openssl version is not below
        // the fix, so the issue is not open for it.
        let packages = parse_ubuntu_manifest(&fixture("ubuntu-manifest.txt")).expect("parse");
        let list: Vec<Package> = packages
            .iter()
            .map(|(name, version)| Package {
                name: name.clone(),
                version: version.clone(),
            })
            .collect();
        let issues = vec![SecurityIssue {
            id: "USN-7001-1".to_owned(),
            package: "openssl".to_owned(),
            fixed_version: Some(packages["openssl"].clone()),
            severity: Severity::High,
            cvss: None,
        }];
        assert!(open_major_issues(&list, &issues, VersionScheme::Deb).is_empty());
        // Without the manifest there is no evidence at all: Unknown carries
        // no package list to check, so nothing can be called fixed.
        assert!(matches!(
            read_build_manifest("ubuntu", None),
            Ok(BuildManifest::Unknown)
        ));
    }
}
