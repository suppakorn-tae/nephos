//! Reads the configured snapshot of distro advisories and upstream builds.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use nephos_store::parse_security_https_url;
use reqwest::{Client, Url};
use serde::Deserialize;
use serde_json::Value;
use time::{Date, macros::format_description};
use uuid::Uuid;

use super::{CandidateBuild, CandidateImage, store::Target};
use crate::download::{Checksum, ChecksumAlgorithm};
use crate::security::{
    BuildManifest, SecurityIssue, parse_debian_feed, parse_ubuntu_feed, read_build_manifest,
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
    #[error("malformed security build evidence JSON at line {line}, column {column}")]
    Json { line: usize, column: usize },
    #[error("feed has no entry for the offered release")]
    MissingRelease,
    #[error("invalid security build evidence: {0}")]
    Invalid(&'static str),
}

impl From<serde_json::Error> for Error {
    fn from(error: serde_json::Error) -> Self {
        Self::Json {
            line: error.line(),
            column: error.column(),
        }
    }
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
    manifest: Option<String>,
    url: String,
    format: String,
    sha256: String,
}

pub(super) struct TargetEvidence<'a> {
    pub issues: Vec<SecurityIssue>,
    builds: &'a [Build],
}

impl Feed {
    pub(super) fn parse(body: &[u8]) -> Result<Self, Error> {
        let mut feed: Self = serde_json::from_slice(body)?;
        if feed.version != 1 {
            return Err(Error::Invalid("unsupported feed version"));
        }
        let mut keys = BTreeSet::new();
        for release in &mut feed.releases {
            let key = (&release.source, &release.distro, &release.release);
            if !keys.insert(key) {
                return Err(Error::Invalid("duplicate source, distro and release"));
            }
            if release.distro == "rocky" {
                continue;
            }
            let mut builds = BTreeMap::new();
            for mut build in release.builds.drain(..) {
                let key = serial_key(&build.serial)?;
                build.validate(&release.distro)?;
                if builds.insert(key, build).is_some() {
                    return Err(Error::Invalid("duplicate build serial"));
                }
            }
            release.builds = builds.into_values().collect();
        }
        Ok(feed)
    }

    pub(super) fn for_target(&self, target: &Target) -> Result<Option<TargetEvidence<'_>>, Error> {
        // Rocky publishes no supported package manifests. Its advisories
        // cannot authorize a download, so leave them unparsed.
        if target.distro == "rocky" {
            return Ok(None);
        }
        let release = self
            .releases
            .iter()
            .find(|row| {
                row.source == target.source
                    && row.distro == target.distro
                    && row.release == target.release
            })
            .ok_or(Error::MissingRelease)?;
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
            _ => None,
        }
        .ok_or(Error::Invalid("unreadable distro advisories"))?;
        if issues.iter().any(|issue| {
            !token(&issue.id)
                || !token(&issue.package)
                || issue
                    .fixed_version
                    .as_deref()
                    .is_some_and(|version| !deb_version(version))
        }) {
            return Err(Error::Invalid(
                "advisory has an invalid id, package or version",
            ));
        }
        Ok(Some(TargetEvidence {
            issues,
            builds: &release.builds,
        }))
    }
}

impl TargetEvidence<'_> {
    pub(super) fn candidate(
        &self,
        release_id: Uuid,
        current: &str,
        pending: Option<&str>,
    ) -> Result<Option<CandidateBuild>, Error> {
        let build = if let Some(serial) = pending {
            let build = self
                .builds
                .iter()
                .find(|build| build.serial == serial)
                .ok_or(Error::Invalid(
                    "feed has no entry for the interrupted build",
                ))?;
            Some(build)
        } else {
            let current = serial_key(current)?;
            match self.builds.last() {
                Some(build) if serial_key(&build.serial)? > current => Some(build),
                _ => None,
            }
        };
        build.map(|build| build.candidate(release_id)).transpose()
    }
}

impl Build {
    fn validate(&mut self, distro: &str) -> Result<(), Error> {
        match read_build_manifest(distro, self.manifest.as_deref()) {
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
        let url = parse_security_https_url(&self.url)
            .filter(|_| matches!(self.format.as_str(), "qcow2" | "raw" | "vmdk" | "ova"))
            .ok_or(Error::Invalid("invalid candidate image URL or format"))?;
        self.url = url.to_string();
        self.checksum()?;
        Ok(())
    }

    fn checksum(&self) -> Result<Checksum, Error> {
        Checksum::new(ChecksumAlgorithm::Sha256, &self.sha256)
            .map_err(|_| Error::Invalid("invalid candidate SHA-256"))
    }

    fn candidate(&self, release_id: Uuid) -> Result<CandidateBuild, Error> {
        let checksum = self.checksum()?;
        Ok(CandidateBuild {
            serial: self.serial.clone(),
            manifest: self.manifest.clone(),
            image: CandidateImage {
                url: self.url.clone(),
                filename: format!(
                    "nephos-{release_id}-{}-{}.{}",
                    self.serial,
                    checksum.hex(),
                    self.format
                ),
                checksum,
            },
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
