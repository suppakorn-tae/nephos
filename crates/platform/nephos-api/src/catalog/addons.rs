//! Signed-in catalog reads and administrator writes for add-on manifests.

use axum::extract::rejection::{JsonRejection, PathRejection};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post};
use axum::{Json, Router};
use nephos_core::addon::{Manifest, Require};
use serde::{Deserialize, Serialize};
use sqlx::types::Json as DbJson;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Caller, Error, ErrorView};

mod store;

#[derive(Serialize, ToSchema)]
pub(crate) struct AddonView {
    id: Uuid,
    name: String,
    title: String,
    description: String,
    enabled: bool,
    builtin: bool,
    requires: Vec<Require>,
    devices: Vec<String>,
    default_tag: String,
    /// Exact versions and aliases from the local cache.
    versions: Vec<CachedVersion>,
    /// Manifest for editing, returned only to administrators.
    #[serde(skip_serializing_if = "Option::is_none")]
    manifest: Option<Manifest>,
}

#[derive(Deserialize, Serialize, ToSchema)]
pub(crate) struct CachedVersion {
    tag: String,
    version: String,
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreateAddon {
    title: String,
    #[serde(default)]
    description: String,
    /// A custom manifest with a static version list.
    manifest: Manifest,
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct EditAddon {
    title: Option<String>,
    description: Option<String>,
    enabled: Option<bool>,
    /// Replacement for a custom manifest, keeping its original name.
    manifest: Option<Manifest>,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum AddonError {
    #[error(transparent)]
    Auth(#[from] Error),
    #[error("no add-on has this id")]
    NotFound,
    #[error("{0}")]
    Invalid(String),
}

impl From<sqlx::Error> for AddonError {
    fn from(error: sqlx::Error) -> Self {
        Self::Auth(error.into())
    }
}

impl IntoResponse for AddonError {
    fn into_response(self) -> Response {
        let (status, error) = match self {
            Self::Auth(error) => return error.into_response(),
            Self::NotFound => (StatusCode::NOT_FOUND, self.to_string()),
            Self::Invalid(message) => (StatusCode::BAD_REQUEST, message),
        };
        (status, Json(ErrorView { error })).into_response()
    }
}

pub(super) fn router() -> Router<AppState> {
    Router::new()
        .route("/api/addons", get(list_addons))
        .route("/api/admin/addons", post(create_addon))
        .route("/api/admin/addons/{id}", patch(edit_addon))
}

#[utoipa::path(
    get, path = "/api/addons", tag = "addons",
    responses(
        (status = 200, description = "Catalog with locally cached versions. Disabled entries and full manifests are visible to administrators only.", body = Vec<AddonView>),
        (status = 401, description = "Not signed in", body = ErrorView),
    )
)]
pub(crate) async fn list_addons(
    State(state): State<AppState>,
    caller: Caller,
) -> Result<Json<Vec<AddonView>>, AddonError> {
    let admin = caller.is_admin();
    let rows = store::list(state.db().pool(), admin).await?;
    Ok(Json(
        rows.into_iter()
            .map(|row| row.view(admin))
            .collect::<Result<_, _>>()?,
    ))
}

#[utoipa::path(
    post, path = "/api/admin/addons", tag = "addons",
    request_body = CreateAddon,
    responses(
        (status = 201, description = "Custom add-on created disabled", body = AddonView),
        (status = 400, description = "Invalid JSON, manifest, or catalog fields", body = ErrorView),
        (status = 401, description = "Not signed in", body = ErrorView),
        (status = 403, description = "Not an administrator", body = ErrorView),
        (status = 409, description = "An add-on already uses this name", body = ErrorView),
    )
)]
pub(crate) async fn create_addon(
    State(state): State<AppState>,
    caller: Caller,
    body: Result<Json<CreateAddon>, JsonRejection>,
) -> Result<(StatusCode, Json<AddonView>), AddonError> {
    caller.require_admin()?;
    let Json(input) = body.map_err(|e| AddonError::Invalid(e.body_text()))?;
    validate_title(&input.title)?;
    let addon = store::create(state.db().pool(), input).await?;
    Ok((StatusCode::CREATED, Json(addon)))
}

#[utoipa::path(
    patch, path = "/api/admin/addons/{id}", tag = "addons",
    params(("id" = Uuid, Path, description = "The add-on's catalog id")),
    request_body = EditAddon,
    responses(
        (status = 200, description = "Add-on updated. Set enabled to false to disable, or true to enable.", body = AddonView),
        (status = 400, description = "Invalid id, JSON, catalog fields, or manifest replacement. Enabling without a successful scratch install of the current manifest also returns this error.", body = ErrorView),
        (status = 401, description = "Not signed in", body = ErrorView),
        (status = 403, description = "Not an administrator", body = ErrorView),
        (status = 404, description = "No add-on has this id", body = ErrorView),
    )
)]
pub(crate) async fn edit_addon(
    State(state): State<AppState>,
    caller: Caller,
    path: Result<Path<Uuid>, PathRejection>,
    body: Result<Json<EditAddon>, JsonRejection>,
) -> Result<Json<AddonView>, AddonError> {
    caller.require_admin()?;
    let Path(id) = path.map_err(|_| AddonError::Invalid("invalid add-on id".into()))?;
    let Json(input) = body.map_err(|e| AddonError::Invalid(e.body_text()))?;
    if let Some(title) = &input.title {
        validate_title(title)?;
    }
    Ok(Json(store::edit(state.db().pool(), id, input).await?))
}

fn validate_title(title: &str) -> Result<(), AddonError> {
    if title.trim().is_empty() {
        return Err(Error::BadRequest("the add-on title must not be empty").into());
    }
    Ok(())
}

#[derive(sqlx::FromRow)]
struct CatalogRow {
    id: Uuid,
    name: String,
    title: String,
    description: String,
    enabled: bool,
    builtin: bool,
    default_tag: String,
    manifest: String,
    versions: DbJson<Vec<CachedVersion>>,
}

impl CatalogRow {
    fn view(self, admin: bool) -> Result<AddonView, AddonError> {
        let manifest = Manifest::from_json(&self.manifest)
            .map_err(|e| Error::Internal(format!("invalid stored add-on {}: {e}", self.id)))?;
        Ok(AddonView {
            id: self.id,
            name: self.name,
            title: self.title,
            description: self.description,
            enabled: self.enabled,
            builtin: self.builtin,
            requires: manifest.requires.clone(),
            devices: manifest.devices.clone(),
            default_tag: self.default_tag,
            versions: self.versions.0,
            manifest: admin.then_some(manifest),
        })
    }
}
