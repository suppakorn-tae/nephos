//! Image sources: the admin-editable upstream sources, their tracks and
//! update rules, and the validation they must pass (IMG-02, IMG-03).

use serde::{Deserialize, Serialize};
use sqlx::Type;
use time::Date;
use uuid::Uuid;

/// Kind of an image source: a distro mirror or a custom URL. Mirrors the
/// `image_source_kind` enum.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Type)]
#[sqlx(type_name = "image_source_kind", rename_all = "lowercase")]
pub enum ImageSourceKind {
    Ubuntu,
    Debian,
    Rocky,
    Url,
}

/// The release track a source follows. Mirrors the `image_track` enum.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, Type)]
#[sqlx(type_name = "image_track", rename_all = "lowercase")]
pub enum ImageTrack {
    #[default]
    Lts,
    Stable,
    All,
}

/// How a source picks releases. Mirrors the `update_rule` enum.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, Type)]
#[sqlx(type_name = "update_rule", rename_all = "lowercase")]
#[allow(non_camel_case_types)]
pub enum UpdateRule {
    #[default]
    Releases_security,
    Manual,
}

/// An admin-editable image source. Mirrors the `image_sources` table.
#[derive(Clone, Debug, PartialEq, Eq, sqlx::FromRow, Serialize)]
pub struct Source {
    /// Permanent id (UUIDv7, AD-09).
    pub id: Uuid,
    /// Unique name.
    pub name: String,
    /// Ubuntu, Debian, Rocky or a custom URL.
    pub source_kind: ImageSourceKind,
    /// The distro the source publishes (`ubuntu`, `debian`, `rocky`, ...).
    pub distro: String,
    /// Where the release index is fetched from, if the tracker reads it.
    pub index_url: Option<String>,
    /// Which track the source offers: `lts`, `stable` or `all`.
    pub track: ImageTrack,
    /// How many recent releases are offered for Create VM.
    pub offered: i16,
    /// Whether the tracker pulls security updates automatically.
    pub update_rule: UpdateRule,
    /// The release offered by default for Create VM, if any.
    pub default_release_id: Option<Uuid>,
    /// How many builds per release are kept.
    pub keep_builds: i16,
    /// The default login user for images built from this source.
    pub default_login_user: String,
    /// Whether the source is enabled.
    pub enabled: bool,
}

const DEFAULT_OFFERED: i16 = 3;
const DEFAULT_KEEP_BUILDS: i16 = 3;

/// Input to create a source. Fields with defaults follow the `image_sources`
/// table defaults.
#[derive(Clone, Debug, Deserialize)]
pub struct CreateSource {
    pub name: String,
    pub source_kind: ImageSourceKind,
    pub distro: String,
    #[serde(default)]
    pub index_url: Option<String>,
    #[serde(default = "default_track")]
    pub track: ImageTrack,
    #[serde(default = "default_offered")]
    pub offered: i16,
    #[serde(default = "default_update_rule")]
    pub update_rule: UpdateRule,
    #[serde(default)]
    pub default_release_id: Option<Uuid>,
    #[serde(default = "default_keep_builds")]
    pub keep_builds: i16,
    pub default_login_user: String,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
}

fn default_track() -> ImageTrack {
    ImageTrack::Lts
}

fn default_offered() -> i16 {
    DEFAULT_OFFERED
}

fn default_update_rule() -> UpdateRule {
    UpdateRule::Releases_security
}

fn default_keep_builds() -> i16 {
    DEFAULT_KEEP_BUILDS
}

fn default_enabled() -> bool {
    true
}

/// Input to `PATCH /api/images/sources/{id}`; only the fields given change.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct UpdateSource {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub source_kind: Option<ImageSourceKind>,
    #[serde(default)]
    pub distro: Option<String>,
    #[serde(default)]
    pub index_url: Option<Option<String>>,
    #[serde(default)]
    pub track: Option<ImageTrack>,
    #[serde(default)]
    pub offered: Option<i16>,
    #[serde(default)]
    pub update_rule: Option<UpdateRule>,
    #[serde(default)]
    pub default_release_id: Option<Option<Uuid>>,
    #[serde(default)]
    pub keep_builds: Option<i16>,
    #[serde(default)]
    pub default_login_user: Option<String>,
    #[serde(default)]
    pub enabled: Option<bool>,
}

/// Why a source failed validation.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum ValidationError {
    #[error("the source name must not be empty")]
    EmptyName,
    #[error("the source name is too long (max 100 characters)")]
    NameTooLong,
    #[error("the distro breaks the naming rule (lower-case letters only)")]
    InvalidDistro,
    #[error("the default login user must not be empty")]
    EmptyLoginUser,
    #[error("the offered count must be greater than zero")]
    OfferedMustBePositive,
    #[error("the keep builds count must be greater than zero")]
    KeepBuildsMustBePositive,
}

impl Source {
    /// Validates the source against the rules of the `image_sources` table
    /// and Nephos policy, returning the first problem found.
    pub fn validate(&self) -> Result<(), ValidationError> {
        if self.name.trim().is_empty() {
            return Err(ValidationError::EmptyName);
        }
        if self.name.len() > 100 {
            return Err(ValidationError::NameTooLong);
        }
        if !self
            .distro
            .as_bytes()
            .iter()
            .all(|b| b.is_ascii_lowercase())
            || self.distro.is_empty()
        {
            return Err(ValidationError::InvalidDistro);
        }
        if self.default_login_user.trim().is_empty() {
            return Err(ValidationError::EmptyLoginUser);
        }
        if self.offered <= 0 {
            return Err(ValidationError::OfferedMustBePositive);
        }
        if self.keep_builds <= 0 {
            return Err(ValidationError::KeepBuildsMustBePositive);
        }
        Ok(())
    }
}

impl CreateSource {
    /// Applies defaults and validates the input, returning a `Source` without
    /// an id (the database assigns it).
    pub fn validate(self) -> Result<Source, ValidationError> {
        let source = Source {
            id: Uuid::now_v7(),
            name: self.name,
            source_kind: self.source_kind,
            distro: self.distro,
            index_url: self.index_url,
            track: self.track,
            offered: self.offered,
            update_rule: self.update_rule,
            default_release_id: self.default_release_id,
            keep_builds: self.keep_builds,
            default_login_user: self.default_login_user,
            enabled: self.enabled,
        };
        source.validate()?;
        Ok(source)
    }
}

/// An image release (a family). Mirrors the `image_releases` table.
#[derive(Clone, Debug, PartialEq, Eq, sqlx::FromRow, Serialize)]
pub struct ImageRelease {
    /// Permanent id (UUIDv7, AD-09).
    pub id: Uuid,
    /// The source the release belongs to, null for a project's custom image.
    pub source_id: Option<Uuid>,
    /// The project the release belongs to, null for a source's release.
    pub project_id: Option<Uuid>,
    /// The distro (`ubuntu`, `debian`, `rocky`, ...).
    pub distro: String,
    /// The release version (`26.04`, `24.04`, ...).
    pub release: String,
    /// The distro codename, if any.
    pub codename: Option<String>,
    /// Human-readable name (`Ubuntu 26.04 LTS`, ...).
    pub display_name: String,
    /// Standard support end date, if known.
    pub eol_standard: Option<Date>,
    /// Whether the release is offered for Create VM.
    pub offered: bool,
    /// The default login user for images built from this release.
    pub login_user: Option<String>,
    /// How many builds per release are kept, overriding the source default.
    pub keep_builds: Option<i16>,
}
