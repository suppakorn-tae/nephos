//! Image API routes for Create VM and source administration (IMG-01..IMG-06).
//!
//! - `GET|POST /api/images/sources` — list/create image sources (administrators).
//! - `GET|PATCH|DELETE /api/images/sources/{id}` — get, update, delete a source
//!   (administrators).
//! - `GET /api/images/families` — offered releases (image families) for Create
//!   VM, with the default release of each source marked (signed-in callers).
//! - `GET /api/images/sources/{id}/releases` — every release of a source
//!   (administrators).
//! - `GET /api/images/builds` — tested image builds (signed-in callers).

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use nephos_prov_image::sources::store;
use nephos_prov_image::sources::{CreateSource, ImageRelease, Source, UpdateSource};
use serde::{Deserialize, Serialize};
use sqlx::FromRow;
use time::OffsetDateTime;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Caller, Error};

/// Path of `GET|POST /api/images/sources`.
pub const SOURCES_PATH: &str = "/api/images/sources";
/// Path of `GET|PATCH|DELETE /api/images/sources/{id}`.
pub const SOURCE_PATH: &str = "/api/images/sources/{id}";
/// Path of `GET /api/images/sources/{id}/releases`.
pub const SOURCE_RELEASES_PATH: &str = "/api/images/sources/{id}/releases";
/// Path of `GET /api/images/families`.
pub const FAMILIES_PATH: &str = "/api/images/families";
/// Path of `GET /api/images/builds`.
pub const BUILDS_PATH: &str = "/api/images/builds";

/// An image source as the API returns it.
#[derive(Debug, Serialize, ToSchema)]
pub struct SourceView {
    /// Permanent id (UUIDv7, AD-09).
    pub id: Uuid,
    /// Unique name.
    pub name: String,
    /// Ubuntu, Debian, Rocky or a custom URL.
    pub source_kind: String,
    /// The distro the source publishes.
    pub distro: String,
    /// Where the release index is fetched from, if the tracker reads it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub index_url: Option<String>,
    /// Which track the source offers: `lts`, `stable` or `all`.
    pub track: String,
    /// How many recent releases are offered for Create VM.
    pub offered: i16,
    /// Whether the tracker pulls security updates automatically.
    pub update_rule: String,
    /// The release offered by default for Create VM, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_release_id: Option<Uuid>,
    /// How many builds per release are kept.
    pub keep_builds: i16,
    /// The default login user for images built from this source.
    pub default_login_user: String,
    /// Whether the source is enabled.
    pub enabled: bool,
}

impl From<Source> for SourceView {
    fn from(source: Source) -> Self {
        Self {
            id: source.id,
            name: source.name,
            source_kind: format!("{:?}", source.source_kind).to_lowercase(),
            distro: source.distro,
            index_url: source.index_url,
            track: format!("{:?}", source.track).to_lowercase(),
            offered: source.offered,
            update_rule: format!("{:?}", source.update_rule).to_lowercase(),
            default_release_id: source.default_release_id,
            keep_builds: source.keep_builds,
            default_login_user: source.default_login_user,
            enabled: source.enabled,
        }
    }
}

/// Body of `POST /api/images/sources`.
#[derive(Debug, Deserialize, ToSchema)]
pub struct CreateSourceRequest {
    /// Unique source name.
    pub name: String,
    /// Ubuntu, Debian, Rocky or a custom URL.
    pub source_kind: String,
    /// The distro the source publishes.
    pub distro: String,
    /// Where the release index is fetched from.
    #[serde(default)]
    pub index_url: Option<String>,
    /// Which track: `lts`, `stable` or `all`.
    #[serde(default)]
    pub track: Option<String>,
    /// How many recent releases are offered.
    #[serde(default)]
    pub offered: Option<i16>,
    /// Whether security updates are pulled automatically.
    #[serde(default)]
    pub update_rule: Option<String>,
    /// The release offered by default, if any.
    #[serde(default)]
    pub default_release_id: Option<Uuid>,
    /// How many builds per release are kept.
    #[serde(default)]
    pub keep_builds: Option<i16>,
    /// The default login user.
    pub default_login_user: String,
    /// Whether the source is enabled.
    #[serde(default)]
    pub enabled: Option<bool>,
}

/// Body of `PATCH /api/images/sources/{id}`; only the fields given change.
#[derive(Debug, Deserialize, ToSchema, Default)]
pub struct UpdateSourceRequest {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub source_kind: Option<String>,
    #[serde(default)]
    pub distro: Option<String>,
    #[serde(default)]
    pub index_url: Option<Option<String>>,
    #[serde(default)]
    pub track: Option<String>,
    #[serde(default)]
    pub offered: Option<i16>,
    #[serde(default)]
    pub update_rule: Option<String>,
    #[serde(default)]
    pub default_release_id: Option<Option<Uuid>>,
    #[serde(default)]
    pub keep_builds: Option<i16>,
    #[serde(default)]
    pub default_login_user: Option<String>,
    #[serde(default)]
    pub enabled: Option<bool>,
}

/// An image release (a family) as the API returns it.
#[derive(Debug, Serialize, ToSchema)]
pub struct FamilyView {
    /// Permanent id (UUIDv7, AD-09).
    pub id: Uuid,
    /// The source the release belongs to.
    pub source_id: Uuid,
    /// The distro (`ubuntu`, `debian`, `rocky`, ...).
    pub distro: String,
    /// The release version (`26.04`, `24.04`, ...).
    pub release: String,
    /// The distro codename, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub codename: Option<String>,
    /// Human-readable name (`Ubuntu 26.04 LTS`, ...).
    pub display_name: String,
    /// Standard support end date, if known.
    #[serde(with = "time::serde::rfc3339::option")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub eol_standard: Option<OffsetDateTime>,
    /// Whether the release is offered for Create VM.
    pub offered: bool,
    /// Whether this is the default release of its source.
    pub is_default: bool,
    /// The default login user for images built from this release.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub login_user: Option<String>,
    /// The logo key the picker shows: the distro name, lower-case (`ubuntu`, `debian`, ...).
    pub logo: String,
}

impl TryFrom<(ImageRelease, bool)> for FamilyView {
    type Error = Error;

    fn try_from((release, is_default): (ImageRelease, bool)) -> Result<Self, Self::Error> {
        Ok(Self {
            id: release.id,
            source_id: release
                .source_id
                .ok_or(Error::Internal("image release has no source".to_string()))?,
            distro: release.distro.clone(),
            release: release.release,
            codename: release.codename,
            display_name: release.display_name,
            eol_standard: release.eol_standard.map(|d| d.midnight().assume_utc()),
            offered: release.offered,
            is_default,
            login_user: release.login_user,
            logo: release.distro,
        })
    }
}

/// A tested image build as the API returns it.
#[derive(Debug, Serialize, ToSchema)]
pub struct BuildView {
    /// Permanent id (UUIDv7, AD-09).
    pub id: Uuid,
    /// The release the build belongs to.
    pub release_id: Uuid,
    /// The build serial.
    pub serial: String,
    /// Why the build was pulled.
    pub reason: String,
    /// The test result.
    pub test_result: String,
    /// When the build was pulled, in UTC.
    #[serde(with = "time::serde::rfc3339")]
    pub pulled_at: OffsetDateTime,
    /// What will not work in a VM made from this build (IMG-09): empty for a
    /// full build, a list of plain-words notes for a basic one. Show them
    /// before the user creates the VM.
    pub limitations: Vec<String>,
}

/// What a basic build (boots, console only) cannot do (IMG-09).
fn limitations_for(test_result: &str) -> Vec<String> {
    if test_result != "basic" {
        return Vec::new();
    }
    [
        "Cloud-init was not confirmed to work: the login user, SSH keys and password may not be set.",
        "The guest agent was not confirmed to work: the IP address, graceful shutdown and password changes may not work.",
        "Use the serial or graphical console to log in.",
    ]
    .map(str::to_owned)
    .to_vec()
}

#[derive(FromRow)]
struct BuildRow {
    id: Uuid,
    release_id: Uuid,
    serial: String,
    reason: String,
    test_result: String,
    pulled_at: OffsetDateTime,
}

fn source_error(error: store::Error) -> Error {
    match error {
        store::Error::NotFound => Error::NotFound,
        store::Error::NameTaken(_) => Error::Conflict("the source name is already taken"),
        store::Error::Invalid(_) => Error::BadRequest("the source is invalid"),
        store::Error::Sql(e) => Error::Internal(e.to_string()),
        store::Error::Http(e) => Error::Internal(e.to_string()),
        store::Error::IndexParse(e) => Error::Internal(e),
    }
}

fn parse_source_kind(value: &str) -> Result<nephos_prov_image::sources::ImageSourceKind, Error> {
    match value {
        "ubuntu" => Ok(nephos_prov_image::sources::ImageSourceKind::Ubuntu),
        "debian" => Ok(nephos_prov_image::sources::ImageSourceKind::Debian),
        "rocky" => Ok(nephos_prov_image::sources::ImageSourceKind::Rocky),
        "url" => Ok(nephos_prov_image::sources::ImageSourceKind::Url),
        _ => Err(Error::BadRequest(
            "source_kind must be ubuntu, debian, rocky or url",
        )),
    }
}

fn parse_track(value: &str) -> Result<nephos_prov_image::sources::ImageTrack, Error> {
    match value {
        "lts" => Ok(nephos_prov_image::sources::ImageTrack::Lts),
        "stable" => Ok(nephos_prov_image::sources::ImageTrack::Stable),
        "all" => Ok(nephos_prov_image::sources::ImageTrack::All),
        _ => Err(Error::BadRequest("track must be lts, stable or all")),
    }
}

fn parse_update_rule(value: &str) -> Result<nephos_prov_image::sources::UpdateRule, Error> {
    match value {
        "releases_security" => Ok(nephos_prov_image::sources::UpdateRule::Releases_security),
        "manual" => Ok(nephos_prov_image::sources::UpdateRule::Manual),
        _ => Err(Error::BadRequest(
            "update_rule must be releases_security or manual",
        )),
    }
}

/// `GET /api/images/sources` — every image source (administrators).
#[utoipa::path(
    get,
    path = "/api/images/sources",
    tag = "images",
    responses(
        (status = 200, description = "The image sources", body = Vec<SourceView>),
        (status = 401, description = "Not signed in", body = crate::auth::ErrorView),
        (status = 403, description = "Only administrators may list sources", body = crate::auth::ErrorView),
    )
)]
pub async fn list_sources(
    State(state): State<AppState>,
    caller: Caller,
) -> Result<Json<Vec<SourceView>>, Error> {
    caller.require_admin()?;
    let pool = state.db().pool();
    let sources = store::list_sources(pool, false)
        .await
        .map_err(source_error)?;
    Ok(Json(sources.into_iter().map(SourceView::from).collect()))
}

/// `POST /api/images/sources` — create an image source (administrators).
#[utoipa::path(
    post,
    path = "/api/images/sources",
    tag = "images",
    request_body = CreateSourceRequest,
    responses(
        (status = 201, description = "The created source", body = SourceView),
        (status = 400, description = "The request cannot be used", body = crate::auth::ErrorView),
        (status = 401, description = "Not signed in", body = crate::auth::ErrorView),
        (status = 403, description = "Only administrators may create sources", body = crate::auth::ErrorView),
        (status = 409, description = "The source name is already taken", body = crate::auth::ErrorView)
    )
)]
pub async fn create_source(
    State(state): State<AppState>,
    caller: Caller,
    Json(body): Json<CreateSourceRequest>,
) -> Result<(StatusCode, Json<SourceView>), Error> {
    caller.require_admin()?;
    let pool = state.db().pool();
    let input = CreateSource {
        name: body.name,
        source_kind: parse_source_kind(&body.source_kind)?,
        distro: body.distro,
        index_url: body.index_url,
        track: body
            .track
            .map(|t| parse_track(&t))
            .transpose()?
            .unwrap_or_default(),
        offered: body.offered.unwrap_or(3),
        update_rule: body
            .update_rule
            .map(|r| parse_update_rule(&r))
            .transpose()?
            .unwrap_or_default(),
        default_release_id: body.default_release_id,
        keep_builds: body.keep_builds.unwrap_or(3),
        default_login_user: body.default_login_user,
        enabled: body.enabled.unwrap_or(true),
    };
    let source = store::create_source(pool, input)
        .await
        .map_err(source_error)?;
    Ok((StatusCode::CREATED, Json(SourceView::from(source))))
}

/// `GET /api/images/sources/{id}` — an image source (administrators).
#[utoipa::path(
    get,
    path = "/api/images/sources/{id}",
    tag = "images",
    params(("id" = Uuid, Path, description = "The source's id")),
    responses(
        (status = 200, description = "The source", body = SourceView),
        (status = 401, description = "Not signed in", body = crate::auth::ErrorView),
        (status = 403, description = "Only administrators may read sources", body = crate::auth::ErrorView),
        (status = 404, description = "The source does not exist", body = crate::auth::ErrorView)
    )
)]
pub async fn get_source(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<Uuid>,
) -> Result<Json<SourceView>, Error> {
    caller.require_admin()?;
    let pool = state.db().pool();
    let source = store::get_source(pool, id).await.map_err(source_error)?;
    Ok(Json(SourceView::from(source)))
}

/// `PATCH /api/images/sources/{id}` — update an image source (administrators).
#[utoipa::path(
    patch,
    path = "/api/images/sources/{id}",
    tag = "images",
    params(("id" = Uuid, Path, description = "The source's id")),
    request_body = UpdateSourceRequest,
    responses(
        (status = 200, description = "The updated source", body = SourceView),
        (status = 400, description = "The request changes nothing or a value is invalid", body = crate::auth::ErrorView),
        (status = 401, description = "Not signed in", body = crate::auth::ErrorView),
        (status = 403, description = "Only administrators may update sources", body = crate::auth::ErrorView),
        (status = 404, description = "The source does not exist", body = crate::auth::ErrorView),
        (status = 409, description = "The source name is already taken", body = crate::auth::ErrorView)
    )
)]
pub async fn update_source(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<Uuid>,
    Json(body): Json<UpdateSourceRequest>,
) -> Result<Json<SourceView>, Error> {
    caller.require_admin()?;
    let pool = state.db().pool();
    let input = UpdateSource {
        name: body.name,
        source_kind: body
            .source_kind
            .map(|v| parse_source_kind(&v))
            .transpose()?,
        distro: body.distro,
        index_url: body.index_url,
        track: body.track.map(|t| parse_track(&t)).transpose()?,
        offered: body.offered,
        update_rule: body
            .update_rule
            .map(|r| parse_update_rule(&r))
            .transpose()?,
        default_release_id: body.default_release_id,
        keep_builds: body.keep_builds,
        default_login_user: body.default_login_user,
        enabled: body.enabled,
    };
    let source = store::update_source(pool, id, input)
        .await
        .map_err(source_error)?;
    Ok(Json(SourceView::from(source)))
}

/// `DELETE /api/images/sources/{id}` — delete an image source (administrators).
#[utoipa::path(
    delete,
    path = "/api/images/sources/{id}",
    tag = "images",
    params(("id" = Uuid, Path, description = "The source's id")),
    responses(
        (status = 204, description = "The source was deleted"),
        (status = 401, description = "Not signed in", body = crate::auth::ErrorView),
        (status = 403, description = "Only administrators may delete sources", body = crate::auth::ErrorView),
        (status = 404, description = "The source does not exist", body = crate::auth::ErrorView)
    )
)]
pub async fn delete_source(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, Error> {
    caller.require_admin()?;
    let pool = state.db().pool();
    store::delete_source(pool, id).await.map_err(source_error)?;
    Ok(StatusCode::NO_CONTENT)
}

/// `GET /api/images/sources/{id}/releases` — every release of a source
/// (administrators).
#[utoipa::path(
    get,
    path = "/api/images/sources/{id}/releases",
    tag = "images",
    params(("id" = Uuid, Path, description = "The source's id")),
    responses(
        (status = 200, description = "The releases of the source", body = Vec<FamilyView>),
        (status = 401, description = "Not signed in", body = crate::auth::ErrorView),
        (status = 403, description = "Only administrators may read releases", body = crate::auth::ErrorView),
        (status = 404, description = "The source does not exist", body = crate::auth::ErrorView)
    )
)]
pub async fn list_source_releases(
    State(state): State<AppState>,
    caller: Caller,
    Path(source_id): Path<Uuid>,
) -> Result<Json<Vec<FamilyView>>, Error> {
    caller.require_admin()?;
    let pool = state.db().pool();
    // The source must exist.
    let source = store::get_source(pool, source_id)
        .await
        .map_err(source_error)?;
    let default_release_id = source.default_release_id;
    let releases = store::list_releases_for_source(pool, source_id)
        .await
        .map_err(source_error)?;
    let views: Vec<FamilyView> = releases
        .into_iter()
        .map(|r| {
            let is_default = default_release_id == Some(r.id);
            TryInto::<FamilyView>::try_into((r, is_default))
        })
        .collect::<Result<_, Error>>()?;
    Ok(Json(views))
}

/// `GET /api/images/families` — offered releases for Create VM, grouped by
/// source, with the default release of each source marked (signed-in callers).
#[utoipa::path(
    get,
    path = "/api/images/families",
    tag = "images",
    responses(
        (status = 200, description = "The offered image families", body = Vec<FamilyView>),
        (status = 401, description = "Not signed in", body = crate::auth::ErrorView),
    )
)]
pub async fn list_families(
    State(state): State<AppState>,
    _caller: Caller,
) -> Result<Json<Vec<FamilyView>>, Error> {
    let pool = state.db().pool();
    let sources = store::list_sources(pool, true)
        .await
        .map_err(source_error)?;
    let mut families: Vec<FamilyView> = Vec::new();
    for source in sources {
        let default_release_id = source.default_release_id;
        let releases = store::list_releases_for_source(pool, source.id)
            .await
            .map_err(source_error)?;
        for release in releases.into_iter().filter(|r| r.offered) {
            let is_default = default_release_id == Some(release.id);
            families.push(TryInto::<FamilyView>::try_into((release, is_default))?);
        }
    }
    families.sort_by_key(|f| f.release.clone());
    Ok(Json(families))
}

/// `GET /api/images/builds` — tested image builds (signed-in callers).
#[utoipa::path(
    get,
    path = "/api/images/builds",
    tag = "images",
    responses(
        (status = 200, description = "The image builds", body = Vec<BuildView>),
        (status = 401, description = "Not signed in", body = crate::auth::ErrorView),
    )
)]
pub async fn list_builds(
    State(state): State<AppState>,
    _caller: Caller,
) -> Result<Json<Vec<BuildView>>, Error> {
    let pool = state.db().pool();
    let rows: Vec<BuildRow> = sqlx::query_as(
        "select b.id, b.release_id, b.serial, b.reason::text, b.test_result::text, b.pulled_at \
         from image_builds b join image_releases r on b.release_id = r.id \
         where b.removed_at is null and r.project_id is null \
         order by pulled_at desc",
    )
    .fetch_all(pool)
    .await
    .map_err(|e| Error::Internal(e.to_string()))?;
    Ok(Json(
        rows.into_iter()
            .map(|r| BuildView {
                id: r.id,
                release_id: r.release_id,
                serial: r.serial.clone(),
                reason: r.reason.clone(),
                limitations: limitations_for(&r.test_result),
                test_result: r.test_result.clone(),
                pulled_at: r.pulled_at,
            })
            .collect(),
    ))
}

#[cfg(test)]
mod limitation_tests {
    use super::limitations_for;

    #[test]
    fn only_basic_builds_carry_limitations() {
        assert!(limitations_for("full").is_empty());
        assert!(limitations_for("failed").is_empty());
        assert!(!limitations_for("basic").is_empty());
    }
}
