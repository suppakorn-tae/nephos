//! Parses upstream version indexes into installable releases and aliases.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;

use flate2::read::MultiGzDecoder;
use semver::Version;
use serde::{Deserialize, de::DeserializeOwned};

use super::{MAX_BODY, RefreshError};

const DOCKER_SUFFIX: &str = "~ubuntu.24.04~noble";

pub(super) struct Snapshot {
    pub rows: BTreeMap<String, Version>,
    // For a verified package index or the uv catalog, absence is evidence
    // that an old alias target is no longer offered.
    pub offered: Option<BTreeSet<Version>>,
    // Whether the feed is an exhaustive release list (Node.js and Go publish
    // one). Absence from it only proves withdrawal when nothing newer is
    // offered, so a truncated response that still holds newer releases cannot
    // remove cached rows.
    pub exhaustive: bool,
}

impl Snapshot {
    /// Whether source-specific completeness evidence shows upstream no longer
    /// offers `version`.
    pub(super) fn withdrawn(&self, rows: &BTreeMap<String, Version>, version: &Version) -> bool {
        match &self.offered {
            Some(offered) => !offered.contains(version),
            None => self.exhaustive && rows.values().all(|value| value <= version),
        }
    }
}

#[derive(Deserialize)]
struct GoRelease {
    version: String,
    stable: bool,
    files: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    #[serde(alias = "filename")]
    name: String,
}

#[derive(Deserialize)]
struct NodeRelease {
    version: String,
    files: Vec<String>,
    lts: NodeLts,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum NodeLts {
    Codename(String),
    Flag(bool),
}

#[derive(Deserialize)]
struct GitHubRelease {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct UvDownload {
    name: String,
    os: String,
    arch: UvArch,
    libc: String,
    prerelease: String,
    variant: Option<String>,
    major: u64,
    minor: u64,
    patch: u64,
    url: Option<String>,
    build: Option<String>,
}

#[derive(Deserialize)]
struct UvArch {
    family: String,
    variant: Option<String>,
}

fn json_releases<T: DeserializeOwned>(
    body: &[u8],
    visit: impl FnMut(T) -> Result<(), RefreshError>,
) -> Result<(), RefreshError> {
    serde_json::from_slice::<Vec<T>>(body)?
        .into_iter()
        .try_for_each(visit)
}

pub(super) fn parse(
    addon: &str,
    default_tag: &'static str,
    body: &[u8],
    uv_catalog: Option<&[u8]>,
) -> Result<Snapshot, RefreshError> {
    let mut lts = None;
    let mut versions = BTreeSet::new();
    let mut offered = None;
    // The Go and Node.js feeds list every release; the paginated Rust feed
    // does not.
    let exhaustive = matches!(addon, "go" | "nodejs");
    match addon {
        "go" => json_releases(body, |release: GoRelease| {
            let filename = format!("{}.linux-amd64.tar.gz", release.version);
            if release.stable && release.files.iter().any(|asset| asset.name == filename) {
                let version = strip_prefix(&release.version, "go")?;
                // Go used short names for initial releases through 1.20.
                if version != "1" && Version::parse(&format!("{version}.0")).is_err() {
                    versions.extend(stable_version(version)?);
                }
            }
            Ok(())
        })?,
        "nodejs" => json_releases(body, |release: NodeRelease| {
            if release.files.iter().any(|file| file == "linux-x64")
                && let Some(version) = stable_version(strip_prefix(&release.version, "v")?)?
            {
                match release.lts {
                    NodeLts::Codename(name)
                        if matches!(name.as_bytes(), [b'A'..=b'Z', rest @ ..]
                            if !rest.is_empty() && rest.iter().all(u8::is_ascii_lowercase)) =>
                    {
                        lts = lts.take().max(Some(version.clone()));
                    }
                    NodeLts::Flag(false) => {}
                    _ => return Err(RefreshError::Lts(release.version)),
                }
                versions.insert(version);
            }
            Ok(())
        })?,
        "rust" => json_releases(body, |release: GitHubRelease| {
            if !release.draft && !release.prerelease {
                versions.extend(stable_version(&release.tag_name)?);
            }
            Ok(())
        })?,
        "python" => {
            let mut builds: BTreeSet<(Version, String)> = BTreeSet::new();
            json_releases(body, |release: GitHubRelease| {
                if !release.draft && !release.prerelease {
                    for asset in release.assets {
                        if let Some(build) = python_version(&asset.name, &release.tag_name)? {
                            builds.insert(build);
                        }
                    }
                }
                Ok(())
            })?;
            let catalog = python_downloads(uv_catalog.ok_or(RefreshError::Unsupported)?)?;
            // A release asset stands for what uv actually downloads only when
            // the catalog offers that exact build of the version; another
            // build of the same patch may not.
            versions.extend(
                builds
                    .into_iter()
                    .filter(|(version, build)| catalog.get(version).is_some_and(|b| b == build))
                    .map(|(version, _)| version),
            );
            offered = Some(catalog.keys().cloned().collect());
        }
        "docker" | "nvidia-cuda" => {
            package_versions(addon, body, &mut versions)?;
            offered = Some(versions.clone());
        }
        _ => return Err(RefreshError::Unsupported),
    }
    let latest = versions
        .last()
        .ok_or(RefreshError::Empty("latest"))?
        .clone();
    let mut rows: BTreeMap<_, _> = versions
        .into_iter()
        .map(|version| (version.to_string(), version))
        .collect();
    if default_tag == "stable" {
        rows.insert("stable".into(), latest.clone());
    }
    if let Some(lts) = lts {
        rows.insert("LTS".into(), lts);
    }
    rows.insert("latest".into(), latest);
    if !rows.contains_key(default_tag) {
        return Err(RefreshError::Empty(default_tag));
    }
    Ok(Snapshot {
        rows,
        offered,
        exhaustive,
    })
}

fn strip_prefix<'a>(value: &'a str, prefix: &str) -> Result<&'a str, RefreshError> {
    value
        .strip_prefix(prefix)
        .ok_or_else(|| RefreshError::Version(value.into()))
}

fn stable_version(value: &str) -> Result<Option<Version>, RefreshError> {
    let version = Version::parse(value).map_err(|_| RefreshError::Version(value.into()))?;
    Ok((version.pre.is_empty() && version.build.is_empty()).then_some(version))
}

/// The stable version of a Linux install asset, with the upstream build ID
/// that identifies the exact artifact.
fn python_version(name: &str, tag: &str) -> Result<Option<(Version, String)>, RefreshError> {
    let name = name.strip_prefix("cpython-").unwrap_or_default();
    let Some((build, flavor)) = name.rsplit_once("-x86_64-unknown-linux-gnu-install_only") else {
        return Ok(None);
    };
    if !matches!(flavor, ".tar.gz" | "_stripped.tar.gz") {
        return Ok(None);
    }
    let (version, id) = build
        .split_once('+')
        .filter(|(_, id)| *id == tag && id.len() == 8 && id.bytes().all(|b| b.is_ascii_digit()))
        .ok_or_else(|| RefreshError::Version(build.into()))?;
    // Python prereleases use suffixes such as 3.15.0a2 instead of SemVer.
    let prefix = version.trim_end_matches(|c: char| c.is_ascii_digit());
    let base = ["a", "b", "rc"]
        .iter()
        .find_map(|suffix| prefix.strip_suffix(suffix));
    if prefix.len() < version.len() && base.is_some_and(|base| Version::parse(base).is_ok()) {
        return Ok(None);
    }
    stable_version(version).map(|version| version.map(|version| (version, id.to_string())))
}

/// The versions uv can install on this platform, mapped to the build of each
/// that uv actually downloads. An entry without a download URL or build cannot
/// stand for an artifact and is rejected.
fn python_downloads(body: &[u8]) -> Result<BTreeMap<Version, String>, RefreshError> {
    let downloads: BTreeMap<String, UvDownload> = serde_json::from_slice(body)?;
    let mut catalog = BTreeMap::new();
    for (key, download) in &downloads {
        if !(download.name == "cpython"
            && download.os == "linux"
            && download.arch.family == "x86_64"
            && download.arch.variant.is_none()
            && download.libc == "gnu"
            && download.prerelease.is_empty()
            && download.variant.is_none())
        {
            continue;
        }
        if download.url.as_deref().is_none_or(str::is_empty) {
            return Err(RefreshError::UvEntry(key.clone()));
        }
        let Some(build) = download.build.as_deref().filter(|build| {
            !build.is_empty() && build.len() == 8 && build.bytes().all(|b| b.is_ascii_digit())
        }) else {
            return Err(RefreshError::UvEntry(key.clone()));
        };
        catalog.insert(
            Version::new(download.major, download.minor, download.patch),
            build.to_string(),
        );
    }
    Ok(catalog)
}

fn apt_release(value: &str, epoch: &str, suffix: &str) -> Result<Option<Version>, RefreshError> {
    let (release, build) = value
        .strip_prefix(epoch)
        .and_then(|value| value.strip_suffix(suffix))
        .and_then(|value| value.rsplit_once('-'))
        .filter(|(_, build)| !build.is_empty() && build.bytes().all(|byte| byte.is_ascii_digit()))
        .ok_or_else(|| RefreshError::Version(value.into()))?;
    // The bundled install scripts require build 1.
    stable_version(release)
        .map(|version| version.filter(|_| build == "1"))
        .map_err(|_| RefreshError::Version(value.into()))
}

fn package_versions(
    addon: &str,
    body: &[u8],
    versions: &mut BTreeSet<Version>,
) -> Result<(), RefreshError> {
    let mut decoded = Vec::new();
    MultiGzDecoder::new(body)
        .take(MAX_BODY as u64 + 1)
        .read_to_end(&mut decoded)?;
    if decoded.len() > MAX_BODY {
        return Err(RefreshError::TooLarge);
    }

    let (mut engine, mut cli) = (BTreeSet::new(), BTreeSet::new());
    let mut containerd = false;
    let index = std::str::from_utf8(&decoded).map_err(|_| RefreshError::Encoding)?;
    for (position, stanza) in index.split("\n\n").enumerate() {
        if stanza.trim().is_empty() {
            continue;
        }
        let field = |name: &'static str| {
            let mut values = stanza.lines().filter_map(|line| {
                let (key, value) = line.split_once(':')?;
                (key == name).then_some(value.trim())
            });
            if let (Some(value), None) = (values.next(), values.next())
                && !value.is_empty()
                && !value.contains(char::is_whitespace)
            {
                return Ok(value);
            }
            Err(RefreshError::PackageField(position + 1, name))
        };
        let (package, version) = (field("Package")?, field("Version")?);
        match (addon, package) {
            ("docker", "docker-ce") => engine.extend(apt_release(version, "5:", DOCKER_SUFFIX)?),
            ("docker", "docker-ce-cli") => cli.extend(apt_release(version, "5:", DOCKER_SUFFIX)?),
            ("docker", "containerd.io") => {
                if !valid_debian_version(version) {
                    return Err(RefreshError::Version(version.into()));
                }
                containerd = true;
            }
            ("nvidia-cuda", name) if name.starts_with("cuda-toolkit-") => {
                let series = &name["cuda-toolkit-".len()..];
                if let Some((major, minor)) = series.split_once('-')
                    && [major, minor]
                        .into_iter()
                        .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
                    && let Some(candidate) = apt_release(version, "", "")?
                    && name == format!("cuda-toolkit-{}-{}", candidate.major, candidate.minor)
                {
                    versions.insert(candidate);
                }
            }
            _ => {}
        }
    }
    versions.extend(engine.intersection(&cli).cloned());
    if addon == "docker" && !containerd && !versions.is_empty() {
        return Err(RefreshError::Empty("containerd.io"));
    }
    Ok(())
}

fn valid_debian_version(version: &str) -> bool {
    let (epoch, remainder) = version.split_once(':').unzip();
    if epoch.is_some_and(|epoch| {
        !epoch.bytes().all(|b| b.is_ascii_digit()) || epoch.parse::<i32>().is_err()
    }) {
        return false;
    }
    let remainder = remainder.unwrap_or(version);
    let (upstream, revision) = match remainder.rsplit_once('-') {
        Some((upstream, revision)) => (upstream, Some(revision)),
        None => (remainder, None),
    };
    upstream.starts_with(|c: char| c.is_ascii_digit())
        && upstream.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(b, b'.' | b'+' | b'~')
                || (b == b':' && epoch.is_some())
                || (b == b'-' && revision.is_some())
        })
        && revision.is_none_or(|revision| {
            !revision.is_empty()
                && revision
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'+' | b'~'))
        })
}
