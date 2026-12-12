//! Add-on manifests: the format (name, icon, category, version source,
//! scripts per distro, required add-ons, devices) prov-addon catalogs use,
//! plus the validation that turns a manifest file into a typed value
//! (ADD-01, ADD-02).
//!
//! Serialization format: JSON (`serde_json`, the workspace's serde format;
//! prov-addon loads manifests as JSON files from disk or a Git catalog).
//! This crate stays I/O-free: parsing and validation only.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// Maximum name length (characters).
const MAX_NAME: usize = 63;
/// Maximum icon length (characters).
const MAX_ICON: usize = 64;
/// Maximum category length (characters).
const MAX_CATEGORY: usize = 32;
/// Maximum distro family length (characters).
const MAX_DISTRO: usize = 32;
/// Maximum device length (characters).
const MAX_DEVICE: usize = 32;
/// Maximum required add-on name length (characters).
const MAX_ADDON: usize = 63;
/// Maximum version string length (characters).
const MAX_VERSION: usize = 64;
/// Maximum tag length (characters).
const MAX_TAG: usize = 32;
/// Maximum script length (characters).
const MAX_SCRIPT: usize = 4096;
/// Maximum upstream URL length (characters).
const MAX_URL: usize = 2048;

/// Result with the manifest error attached.
pub type ManifestResult<T> = std::result::Result<T, ManifestError>;

/// One add-on manifest: the file prov-addon loads for every add-on in its
/// catalog (ADD-01). Unknown fields are rejected, required fields are
/// enforced by serde, and every field is validated semantically by
/// [`Manifest::from_json`], so a malformed manifest never reaches prov-addon.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    /// Short name users pick and providers install, e.g. `go`, `nodejs`,
    /// `python`, `rust`, `docker`, `nvidia-cuda`.
    pub name: String,
    /// Icon the dashboard shows next to the add-on, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    /// Category the dashboard groups add-ons by, e.g. `language`, `runtime`,
    /// `driver`, `tool`.
    pub category: String,
    /// Where versions come from: a pinned list or an upstream URL (ADD-04).
    pub version: VersionSource,
    /// Install and verify scripts, keyed by distro family
    /// (`debian`, `ubuntu`, `rocky`, …). At least one distro is required.
    #[serde(default)]
    pub scripts: BTreeMap<String, Scripts>,
    /// Add-ons this one needs; prov-addon installs requirements first
    /// (ADD-05).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requires: Vec<Require>,
    /// Devices the host must provide, e.g. `gpu`, `kvm`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub devices: Vec<Device>,
}

impl Manifest {
    /// Parses one JSON manifest and validates every field; the error names
    /// the field that failed.
    pub fn from_json(text: &str) -> ManifestResult<Self> {
        let this: Manifest = serde_json::from_str(text).map_err(ManifestError::InvalidJson)?;
        this.validate()?;
        Ok(this)
    }

    /// Validates every field semantically; returns the first problem found.
    fn validate(&self) -> ManifestResult<()> {
        validate_name(&self.name)?;
        if let Some(icon) = &self.icon {
            validate_icon(icon)?;
        }
        validate_category(&self.category)?;
        self.version.validate()?;
        if self.scripts.is_empty() {
            return Err(ManifestError::NoScripts);
        }
        for (distro, scripts) in &self.scripts {
            let b = distro.as_bytes();
            if b.is_empty() || b.len() > MAX_DISTRO || !is_family(b) {
                return Err(ManifestError::InvalidScript {
                    distro: distro.clone(),
                    reason: "distro must be 1-32 lowercase letters, digits or '-', starting with a letter".to_owned(),
                });
            }
            scripts.validate(distro)?;
        }
        let mut seen_addon: Vec<String> = Vec::new();
        for require in &self.requires {
            if seen_addon.contains(&require.addon) {
                return Err(ManifestError::DuplicateRequire(require.addon.clone()));
            }
            seen_addon.push(require.addon.clone());
            require.validate()?;
        }
        let mut seen_device: Vec<String> = Vec::new();
        for device in &self.devices {
            if seen_device.contains(device) {
                return Err(ManifestError::DuplicateDevice(device.clone()));
            }
            seen_device.push(device.clone());
            validate_device(device)?;
        }
        Ok(())
    }
}

/// Where the add-on's versions come from (ADD-04).
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub enum VersionSource {
    /// A pinned list: version + tag, exactly one preferred (the default the
    /// user gets when picking the add-on).
    #[serde(rename = "static")]
    Static { versions: Vec<Version> },
    /// Fetch the list from this URL; prov-addon caches it (no toolchain code
    /// in core).
    #[serde(rename = "upstream")]
    Upstream { url: String },
}

impl VersionSource {
    fn validate(&self) -> ManifestResult<()> {
        match self {
            VersionSource::Static { versions } => {
                if versions.is_empty() {
                    return Err(ManifestError::InvalidVersionSource(
                        "static: at least one version is required".to_owned(),
                    ));
                }
                let mut preferred = 0;
                for version in versions {
                    version.validate()?;
                    if version.preferred {
                        preferred += 1;
                    }
                }
                if preferred != 1 {
                    return Err(ManifestError::InvalidVersionSource(
                        "static: exactly one version must be preferred".to_owned(),
                    ));
                }
                Ok(())
            }
            VersionSource::Upstream { url } => {
                if url.is_empty() || url.len() > MAX_URL || !url.starts_with("https://") {
                    return Err(ManifestError::InvalidVersionSource(format!(
                        "upstream: url must be non-empty, at most {MAX_URL} characters and start with https://, got {url:?}"
                    )));
                }
                Ok(())
            }
        }
    }
}

/// One listed version with its tag, shown as `version · tag`.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct Version {
    /// The version, e.g. `24.11.1`.
    pub version: String,
    /// The tag shown next to it, e.g. `LTS`, `latest`, `stable`.
    pub tag: String,
    /// Whether this is the default the user gets when picking the add-on;
    /// exactly one entry of a `static` source is preferred.
    #[serde(default)]
    pub preferred: bool,
}

impl Version {
    fn validate(&self) -> ManifestResult<()> {
        let b = self.version.as_bytes();
        if b.is_empty() || b.len() > MAX_VERSION || !is_version_string(b) {
            return Err(ManifestError::InvalidVersionSource(format!(
                "version {:?} must be a non-empty dot-separated list of numbers, e.g. `24.11.1`",
                self.version
            )));
        }
        let b = self.tag.as_bytes();
        if b.is_empty()
            || b.len() > MAX_TAG
            || !b[0].is_ascii_alphanumeric()
            || !b[b.len() - 1].is_ascii_alphanumeric()
            || b.iter().any(|c| !(c.is_ascii_alphanumeric() || *c == b'-'))
        {
            return Err(ManifestError::InvalidVersionSource(format!(
                "tag {:?} must be 1-32 letters, digits or '-', starting and ending with a letter or digit",
                self.tag
            )));
        }
        Ok(())
    }
}

/// The scripts prov-addon runs for one distro family (ADD-01).
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct Scripts {
    /// The install script (cloud-init / guest agent), required.
    pub install: String,
    /// The verify script, optional; when absent the add-on is assumed ready
    /// once install finishes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verify: Option<String>,
}

impl Scripts {
    fn validate(&self, distro: &str) -> ManifestResult<()> {
        if self.install.is_empty() || self.install.len() > MAX_SCRIPT {
            return Err(ManifestError::InvalidScript {
                distro: distro.to_owned(),
                reason: format!(
                    "install must be a non-empty script of at most {MAX_SCRIPT} characters"
                ),
            });
        }
        if let Some(verify) = &self.verify
            && (verify.is_empty() || verify.len() > MAX_SCRIPT)
        {
            return Err(ManifestError::InvalidScript {
                distro: distro.to_owned(),
                reason: format!(
                    "verify must be a non-empty script of at most {MAX_SCRIPT} characters"
                ),
            });
        }
        Ok(())
    }
}

/// An add-on this one needs; prov-addon installs requirements first (ADD-05).
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct Require {
    /// The required add-on's `name`.
    pub addon: String,
    /// Version constraint, if any, e.g. `>= 3.11`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

impl Require {
    fn validate(&self) -> ManifestResult<()> {
        let b = self.addon.as_bytes();
        if b.is_empty() || b.len() > MAX_ADDON || !is_label(b) {
            return Err(ManifestError::InvalidRequire {
                addon: self.addon.clone(),
                reason: "1-63 lowercase letters, digits or '-', starting and ending with a letter or digit".to_owned(),
            });
        }
        if let Some(version) = &self.version
            && (version.is_empty() || version.len() > MAX_VERSION)
        {
            return Err(ManifestError::InvalidRequire {
                addon: self.addon.clone(),
                reason: "version constraint must be non-empty and at most 64 characters".to_owned(),
            });
        }
        Ok(())
    }
}

/// Why reading or validating a manifest failed; every variant names the
/// field that is wrong.
#[derive(Debug, thiserror::Error)]
pub enum ManifestError {
    /// The file is not valid JSON (also covers wrong types, unknown fields
    /// and missing required fields — serde's message names the field).
    #[error("the manifest is not valid JSON: {0}")]
    InvalidJson(#[from] serde_json::Error),
    /// The `name` field broke its rule.
    #[error(
        "invalid add-on name {0:?}: 1-63 lowercase letters, digits or '-', starting and ending with a letter or digit"
    )]
    InvalidName(String),
    /// The `icon` field broke its rule.
    #[error("invalid icon {0:?}: 1-64 lowercase letters, digits or '-'")]
    InvalidIcon(String),
    /// The `category` field broke its rule.
    #[error(
        "invalid category {0:?}: 1-32 lowercase letters, digits or '-', starting with a letter"
    )]
    InvalidCategory(String),
    /// The `version` field broke its rule.
    #[error("invalid version source: {0}")]
    InvalidVersionSource(String),
    /// A script of one distro broke its rule.
    #[error("invalid script for distro {distro:?}: {reason}")]
    InvalidScript { distro: String, reason: String },
    /// A required add-on broke its rule.
    #[error("invalid required add-on {addon:?}: {reason}")]
    InvalidRequire { addon: String, reason: String },
    /// The `devices` field broke its rule.
    #[error("invalid device {0:?}: 1-32 lowercase letters, digits or '-', starting with a letter")]
    InvalidDevice(String),
    /// The same required add-on appears twice.
    #[error("duplicate required add-on {0:?}")]
    DuplicateRequire(String),
    /// The same device appears twice.
    #[error("duplicate device {0:?}")]
    DuplicateDevice(String),
    /// No distro declares an install script.
    #[error("manifests must declare install scripts for at least one distro")]
    NoScripts,
}

/// A device the host must provide, e.g. `gpu` or `kvm`.
pub type Device = String;

/// `^[a-z0-9][a-z0-9-]*[a-z0-9]$` (a single lowercase letter or digit is
/// also fine): used for `name` and required add-ons. Boundaries are
/// lowercase-or-digit only — uppercase slips in nowhere.
fn is_label(b: &[u8]) -> bool {
    match b.len() {
        0 => false,
        1 => b[0].is_ascii_lowercase() || b[0].is_ascii_digit(),
        _ => {
            (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
                && (b[b.len() - 1].is_ascii_lowercase() || b[b.len() - 1].is_ascii_digit())
                && b[1..b.len() - 1]
                    .iter()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
        }
    }
}

/// `^[a-z][a-z0-9-]*$`: used for `category`, distro keys, `devices`, tags.
fn is_family(b: &[u8]) -> bool {
    !b.is_empty()
        && b[0].is_ascii_lowercase()
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
}

/// A dot-separated list of non-empty digit groups, e.g. `24.11.1`.
fn is_version_string(b: &[u8]) -> bool {
    !b.is_empty()
        && b.iter().all(|c| c.is_ascii_digit() || *c == b'.')
        && b.split(|c| *c == b'.').all(|part| !part.is_empty())
}

fn validate_name(value: &str) -> ManifestResult<()> {
    let b = value.as_bytes();
    if b.is_empty() || b.len() > MAX_NAME || !is_label(b) {
        return Err(ManifestError::InvalidName(value.to_owned()));
    }
    Ok(())
}

fn validate_icon(value: &str) -> ManifestResult<()> {
    let b = value.as_bytes();
    if b.is_empty() || b.len() > MAX_ICON || !is_label(b) {
        return Err(ManifestError::InvalidIcon(value.to_owned()));
    }
    Ok(())
}

fn validate_category(value: &str) -> ManifestResult<()> {
    let b = value.as_bytes();
    if b.is_empty() || b.len() > MAX_CATEGORY || !is_family(b) {
        return Err(ManifestError::InvalidCategory(value.to_owned()));
    }
    Ok(())
}

fn validate_device(value: &str) -> ManifestResult<()> {
    let b = value.as_bytes();
    if b.is_empty() || b.len() > MAX_DEVICE || !is_family(b) {
        return Err(ManifestError::InvalidDevice(value.to_owned()));
    }
    Ok(())
}
