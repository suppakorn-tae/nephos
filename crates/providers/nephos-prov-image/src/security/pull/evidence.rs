//! Reads the configured snapshot of distro advisories and upstream builds.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use reqwest::{Client, Url};
use serde::Deserialize;
use serde_json::Value;
use time::{Date, macros::format_description};

use super::{CandidateBuild, CandidateImage, store::Target};
use crate::download::{Checksum, ChecksumAlgorithm};
use crate::security::{
    BuildManifest, SecurityIssue, parse_debian_feed, parse_rocky_feed, parse_ubuntu_feed,
    read_build_manifest,
};

const MAX_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub(super) enum Error {
    #[error("security build evidence source is not configured")]
    Unconfigured,
    #[error("security build evidence request failed: {0}")]
    Http(#[source] reqwest::Error),
    #[error("security build evidence returned HTTP {0}")]
    Status(reqwest::StatusCode),
    #[error("security build evidence JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("invalid security build evidence: {0}")]
    Invalid(&'static str),
}

pub(super) fn client() -> Result<Client, Error> {
    Client::builder()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(60))
        .build()
        .map_err(http_error)
}

fn http_error(error: reqwest::Error) -> Error {
    Error::Http(error.without_url())
}

pub(super) async fn fetch(client: &Client, url: Url) -> Result<Vec<u8>, Error> {
    let mut response = client.get(url).send().await.map_err(http_error)?;
    if response.status() != reqwest::StatusCode::OK {
        return Err(Error::Status(response.status()));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(http_error)? {
        if chunk.len() > MAX_BYTES - body.len() {
            return Err(Error::Invalid("feed exceeds 64 MiB"));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

#[derive(Deserialize)]
pub(super) struct Feed {
    version: u32,
    releases: Vec<Release>,
}

#[derive(Deserialize)]
struct Release {
    source: String,
    distro: String,
    release: String,
    advisories: Value,
    builds: Vec<Build>,
}

#[derive(Deserialize)]
struct Build {
    serial: String,
    manifest: String,
    url: Url,
    format: String,
    sha256: String,
}

impl Feed {
    pub(super) fn parse(body: &[u8]) -> Result<Self, Error> {
        let feed: Self = serde_json::from_slice(body)?;
        if feed.version != 1 {
            return Err(Error::Invalid("unsupported feed version"));
        }
        let mut keys = BTreeSet::new();
        for release in &feed.releases {
            let key = (&release.source, &release.distro, &release.release);
            if !keys.insert(key) {
                return Err(Error::Invalid("duplicate source, distro and release"));
            }
        }
        Ok(feed)
    }

    pub(super) fn for_target(
        &self,
        target: &Target,
        current_serial: &str,
    ) -> Result<(Vec<SecurityIssue>, Option<CandidateBuild>), Error> {
        let release = self
            .releases
            .iter()
            .find(|row| {
                row.source == target.source
                    && row.distro == target.distro
                    && row.release == target.release
            })
            .ok_or(Error::Invalid("feed has no entry for the offered release"))?;
        let advisories = release.advisories.to_string();
        let issues = match target.distro.as_str() {
            "ubuntu" => parse_ubuntu_feed(&advisories, &target.release).ok(),
            "debian" => {
                let codename = target
                    .codename
                    .as_deref()
                    .ok_or(Error::Invalid("Debian release has no codename"))?;
                parse_debian_feed(&advisories, codename).ok()
            }
            "rocky" => parse_rocky_feed(&advisories, &target.release).ok(),
            _ => None,
        }
        .ok_or(Error::Invalid("unreadable distro advisories"))?;
        if issues.iter().any(|issue| {
            !token(&issue.id)
                || !token(&issue.package)
                || issue.fixed_version.as_deref().is_some_and(|version| {
                    if target.distro == "rocky" {
                        !token(version)
                    } else {
                        !deb_version(version)
                    }
                })
        }) {
            return Err(Error::Invalid(
                "advisory has an invalid id, package or version",
            ));
        }
        let current = serial_key(current_serial)?;
        let mut builds = BTreeMap::new();
        for build in &release.builds {
            let key = serial_key(&build.serial)?;
            let image = build.image(target)?;
            if builds.insert(key, (build, image)).is_some() {
                return Err(Error::Invalid("duplicate build serial"));
            }
        }
        let candidate =
            builds
                .pop_last()
                .filter(|(key, _)| *key > current)
                .map(|(_, (build, image))| CandidateBuild {
                    serial: build.serial.clone(),
                    manifest: Some(build.manifest.clone()),
                    image,
                });
        Ok((issues, candidate))
    }
}

impl Build {
    fn image(&self, target: &Target) -> Result<CandidateImage, Error> {
        match read_build_manifest(&target.distro, Some(&self.manifest)) {
            Ok(BuildManifest::Packages(packages))
                if packages
                    .iter()
                    .all(|(name, version)| token(name) && deb_version(version)) => {}
            _ => {
                return Err(Error::Invalid(
                    "candidate package manifest is missing, unsupported or malformed",
                ));
            }
        }
        let url = &self.url;
        if url.scheme() != "https"
            || url.host().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
            || url.as_str().len() > 2048
            || !matches!(self.format.as_str(), "qcow2" | "raw" | "vmdk" | "ova")
        {
            return Err(Error::Invalid("invalid candidate image URL or format"));
        }
        let checksum = Checksum::new(ChecksumAlgorithm::Sha256, &self.sha256)
            .map_err(|_| Error::Invalid("invalid candidate SHA-256"))?;
        Ok(CandidateImage {
            url: url.to_string(),
            filename: format!(
                "nephos-{}-{}-{}.{}",
                target.release_id,
                self.serial,
                checksum.hex(),
                self.format
            ),
            checksum,
        })
    }
}

fn token(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_graphic())
}

fn deb_version(value: &str) -> bool {
    let (version, has_epoch) = match value.split_once(':') {
        Some((epoch, version))
            if epoch.bytes().all(|b| b.is_ascii_digit()) && epoch.parse::<u64>().is_ok() =>
        {
            (version, true)
        }
        Some(_) => return false,
        None => (value, false),
    };
    let (upstream, revision) = version
        .rsplit_once('-')
        .map_or((version, None), |(upstream, revision)| {
            (upstream, Some(revision))
        });
    let common = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'+' | b'~');
    upstream.as_bytes().first().is_some_and(u8::is_ascii_digit)
        && upstream
            .bytes()
            .all(|b| common(b) || b == b'-' || (has_epoch && b == b':'))
        && revision.is_none_or(|r| !r.is_empty() && r.bytes().all(common))
}

fn serial_key(serial: &str) -> Result<(Date, u32), Error> {
    let bad = Error::Invalid("serial must be YYYYMMDD with an optional numeric revision");
    let (date, revision) = match serial.split_once(['.', '-']) {
        Some((date, suffix)) if suffix.bytes().all(|byte| byte.is_ascii_digit()) => (
            date,
            suffix
                .parse()
                .map_err(|_| Error::Invalid("invalid serial revision"))?,
        ),
        Some(_) => return Err(bad),
        None => (serial, 0),
    };
    if date.len() != 8 || !date.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(bad);
    }
    let date = Date::parse(date, format_description!("[year][month][day]")).map_err(|_| bad)?;
    Ok((date, revision))
}
