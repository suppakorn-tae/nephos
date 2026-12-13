//! Parses upstream version indexes into installable releases and aliases.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;

use flate2::read::MultiGzDecoder;
use semver::Version;
use serde::{Deserialize, de::DeserializeOwned};

use super::{MAX_BODY, RefreshError};

const DOCKER_SUFFIX: &str = "~ubuntu.24.04~noble";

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

fn json_releases<T: DeserializeOwned>(
    body: &[u8],
    visit: impl FnMut(T) -> Result<(), RefreshError>,
) -> Result<bool, RefreshError> {
    let releases: Vec<T> = serde_json::from_slice(body)?;
    let empty = releases.is_empty();
    releases.into_iter().try_for_each(visit)?;
    Ok(empty)
}

pub(super) fn parse(
    addon: &str,
    default_tag: &'static str,
    body: &[u8],
) -> Result<BTreeMap<String, Version>, RefreshError> {
    let mut lts = None;
    let mut versions = BTreeSet::new();
    let empty = match addon {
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
                    NodeLts::Codename(name) if !name.is_empty() => {
                        lts = lts.take().max(Some(version.clone()));
                    }
                    NodeLts::Flag(false) => {}
                    _ => return Err(RefreshError::Lts(release.version)),
                }
                versions.insert(version);
            }
            Ok(())
        })?,
        "rust" | "python" => json_releases(body, |release: GitHubRelease| {
            if !release.draft && !release.prerelease {
                if addon == "rust" {
                    versions.extend(stable_version(&release.tag_name)?);
                } else {
                    for asset in release.assets {
                        versions.extend(python_version(&asset.name)?);
                    }
                }
            }
            Ok(())
        })?,
        "docker" | "nvidia-cuda" => package_versions(addon, body, &mut versions)?,
        _ => return Err(RefreshError::Unsupported),
    };
    // Only an empty upstream index can clear a cache.
    if empty {
        return Ok(BTreeMap::new());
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
    Ok(rows)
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

fn python_version(name: &str) -> Result<Option<Version>, RefreshError> {
    let name = name.strip_prefix("cpython-").unwrap_or_default();
    let Some((build, flavor)) = name.rsplit_once("-x86_64-unknown-linux-gnu-install_only") else {
        return Ok(None);
    };
    if !matches!(flavor, ".tar.gz" | "_stripped.tar.gz") {
        return Ok(None);
    }
    let (version, _) = build
        .split_once('+')
        .ok_or_else(|| RefreshError::Version(build.into()))?;
    // Python prereleases use suffixes such as 3.15.0a2 instead of SemVer.
    let prefix = version.trim_end_matches(|c: char| c.is_ascii_digit());
    let base = ["a", "b", "rc"]
        .iter()
        .find_map(|suffix| prefix.strip_suffix(suffix));
    if prefix.len() < version.len() && base.is_some_and(|base| Version::parse(base).is_ok()) {
        return Ok(None);
    }
    stable_version(version)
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
) -> Result<bool, RefreshError> {
    let mut decoded = Vec::new();
    MultiGzDecoder::new(body)
        .take(MAX_BODY as u64 + 1)
        .read_to_end(&mut decoded)?;
    if decoded.len() > MAX_BODY {
        return Err(RefreshError::TooLarge);
    }

    let (mut engine, mut cli) = (BTreeSet::new(), BTreeSet::new());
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
            ("nvidia-cuda", name) if name.starts_with("cuda-toolkit-") => {
                let series = name.trim_start_matches("cuda-toolkit-");
                if let Some((major, minor)) = series.split_once('-')
                    && let (Ok(major), Ok(minor)) = (major.parse::<u64>(), minor.parse::<u64>())
                    && let Some(candidate) = apt_release(version, "", "")?
                    && (major, minor) == (candidate.major, candidate.minor)
                {
                    versions.insert(candidate);
                }
            }
            _ => {}
        }
    }
    versions.extend(engine.intersection(&cli).cloned());
    Ok(index.trim().is_empty())
}
