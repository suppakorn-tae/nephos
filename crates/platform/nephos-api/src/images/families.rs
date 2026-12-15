//! Shared and upstream image families offered to signed-in users.

use axum::{Json, extract::State};
use nephos_prov_image::sources::{ImageRelease, store};
use serde::Serialize;
use time::OffsetDateTime;
use utoipa::ToSchema;
use uuid::Uuid;

use super::handlers::source_error;
use crate::AppState;
use crate::auth::{Caller, Error};

/// An image release (a family) as the API returns it.
#[derive(Debug, Serialize, ToSchema)]
pub struct FamilyView {
    /// Permanent id (UUIDv7, AD-09).
    pub id: Uuid,
    /// The upstream source, if the release tracks one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_id: Option<Uuid>,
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

impl From<(ImageRelease, bool)> for FamilyView {
    fn from((release, is_default): (ImageRelease, bool)) -> Self {
        Self {
            id: release.id,
            source_id: release.source_id,
            distro: release.distro.clone(),
            release: release.release,
            codename: release.codename,
            display_name: release.display_name,
            eol_standard: release.eol_standard.map(|d| d.midnight().assume_utc()),
            offered: release.offered,
            is_default,
            login_user: release.login_user,
            logo: release.distro,
        }
    }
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
            families.push(FamilyView::from((release, is_default)));
        }
    }
    let shared: Vec<ImageRelease> = sqlx::query_as(
        "select * from image_releases
         where source_id is null and project_id is null and offered",
    )
    .fetch_all(pool)
    .await?;
    families.extend(
        shared
            .into_iter()
            .map(|release| FamilyView::from((release, false))),
    );
    families.sort_by_key(|f| f.release.clone());
    Ok(Json(families))
}
