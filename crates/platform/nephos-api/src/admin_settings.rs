//! Administrator-only API for editable platform settings.

use std::collections::HashMap;

use axum::extract::{Path, State, rejection::JsonRejection};
use axum::http::StatusCode;
use axum::response::ErrorResponse;
use axum::routing::{get, put};
use axum::{Json, Router, middleware};
use nephos_store::{
    DEFAULT_CPU_TYPE, DEFAULT_CPU_TYPE_KEY, DEFAULT_GATEWAY_CPUUNITS, DEFAULT_GATEWAY_MEMORY_MIB,
    DEFAULT_GATEWAY_SWAP_MIB, DEFAULT_PROJECT_QUOTA_KEY, DEFAULT_VM_MEMORY_OVERHEAD_MIB,
    GATEWAY_CPUUNITS_KEY, GATEWAY_MEMORY_MIB_KEY, GATEWAY_SWAP_MIB_KEY, MAX_PROJECTS_PER_USER_KEY,
    PROJECTS_CREATION_KEY, SECURITY_EVIDENCE_URL_KEY, VM_MEMORY_OVERHEAD_MIB_KEY,
    set_admin_setting, validate_admin_setting,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use utoipa::ToSchema;

use crate::AppState;
use crate::auth::{Caller, Error, ErrorView};

/// Path of `GET /api/admin/settings`.
pub const SETTINGS_PATH: &str = "/api/admin/settings";
/// Path of `PUT /api/admin/settings/{key}`.
pub const SETTING_PATH: &str = "/api/admin/settings/{key}";

/// One editable setting and its current override and default.
#[derive(Debug, Serialize, ToSchema)]
pub struct SettingView {
    /// The setting key.
    pub key: &'static str,
    /// Stored override, or null when unset.
    pub value: Value,
    /// Value used when the override is unset.
    pub default: Value,
    /// What the setting controls.
    pub description: &'static str,
}

/// The replacement value for a setting.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(try_from = "Map<String, Value>")]
pub struct SettingRequest {
    /// Set to null to restore the default.
    pub value: Value,
}

impl TryFrom<Map<String, Value>> for SettingRequest {
    type Error = &'static str;

    fn try_from(mut fields: Map<String, Value>) -> Result<Self, Self::Error> {
        let value = fields.remove("value").ok_or("missing value field")?;
        Ok(Self { value })
    }
}

fn definitions() -> [(&'static str, Value, &'static str); 9] {
    [
        (
            DEFAULT_CPU_TYPE_KEY,
            json!(DEFAULT_CPU_TYPE),
            "Default CPU type for new Virtual Machines",
        ),
        (
            GATEWAY_MEMORY_MIB_KEY,
            json!(DEFAULT_GATEWAY_MEMORY_MIB),
            "Memory for a new VPC gateway, in MiB",
        ),
        (
            GATEWAY_CPUUNITS_KEY,
            json!(DEFAULT_GATEWAY_CPUUNITS),
            "CPU weight for a new VPC gateway",
        ),
        (
            GATEWAY_SWAP_MIB_KEY,
            json!(DEFAULT_GATEWAY_SWAP_MIB),
            "Swap for a new VPC gateway, in MiB",
        ),
        (
            DEFAULT_PROJECT_QUOTA_KEY,
            json!({}),
            "Default quota for new projects",
        ),
        (
            MAX_PROJECTS_PER_USER_KEY,
            Value::Null,
            "Maximum live projects created by a non-admin user",
        ),
        (
            VM_MEMORY_OVERHEAD_MIB_KEY,
            json!(DEFAULT_VM_MEMORY_OVERHEAD_MIB),
            "Per-Virtual Machine memory overhead counted in host capacity, in MiB",
        ),
        (
            PROJECTS_CREATION_KEY,
            json!({"mode": "open"}),
            "Who may create projects",
        ),
        (
            SECURITY_EVIDENCE_URL_KEY,
            Value::Null,
            "Trusted HTTPS feed for image security pulls. Unset disables the pull.",
        ),
    ]
}

/// `GET /api/admin/settings` — current overrides and defaults for editable settings.
#[utoipa::path(
    get,
    path = "/api/admin/settings",
    tag = "admin",
    responses(
        (status = 200, description = "Editable platform settings", body = Vec<SettingView>),
        (status = 401, description = "Not signed in", body = crate::auth::ErrorView),
        (status = 403, description = "Only administrators may read settings", body = crate::auth::ErrorView),
    )
)]
pub async fn list_settings(
    State(state): State<AppState>,
    caller: Caller,
) -> Result<Json<Vec<SettingView>>, Error> {
    caller.require_admin()?;
    let definitions = definitions();
    let keys = definitions.each_ref().map(|(key, _, _)| *key);
    let mut stored: HashMap<String, Value> =
        sqlx::query_as("SELECT key, value FROM settings WHERE key = ANY($1)")
            .bind(&keys[..])
            .fetch_all(state.db().pool())
            .await?
            .into_iter()
            .collect();
    Ok(Json(
        definitions
            .into_iter()
            .map(|(key, default, description)| SettingView {
                key,
                value: stored
                    .remove(key)
                    .filter(|value| {
                        key != SECURITY_EVIDENCE_URL_KEY
                            || validate_admin_setting(key, value).is_ok()
                    })
                    .unwrap_or(Value::Null),
                default,
                description,
            })
            .collect(),
    ))
}

/// `PUT /api/admin/settings/{key}` — replace or reset an editable setting.
#[utoipa::path(
    put,
    path = "/api/admin/settings/{key}",
    tag = "admin",
    params(("key" = String, Path, description = "An editable setting key. Set image.security_evidence_url to a trusted HTTPS feed URL, or null to disable security build pulls.")),
    request_body = SettingRequest,
    responses(
        (status = 204, description = "Setting updated or reset"),
        (status = 400, description = "Missing or invalid setting value", body = crate::auth::ErrorView),
        (status = 401, description = "Not signed in", body = crate::auth::ErrorView),
        (status = 403, description = "Only administrators may change settings", body = crate::auth::ErrorView),
        (status = 404, description = "The setting key is not editable", body = crate::auth::ErrorView),
    )
)]
pub async fn put_setting(
    State(state): State<AppState>,
    caller: Caller,
    Path(key): Path<String>,
    request: Result<Json<SettingRequest>, JsonRejection>,
) -> Result<StatusCode, ErrorResponse> {
    caller.require_admin()?;
    if !definitions().iter().any(|(allowed, _, _)| *allowed == key) {
        return Err((
            StatusCode::NOT_FOUND,
            Json(ErrorView {
                error: "setting is not editable".to_owned(),
            }),
        )
            .into());
    }
    let Json(request) =
        request.map_err(|_| Error::BadRequest("send a JSON object with a value field"))?;
    if !request.value.is_null() {
        validate_admin_setting(&key, &request.value).map_err(Error::BadRequest)?;
    }
    set_admin_setting(state.db().pool(), &key, &request.value, caller.id())
        .await
        .map_err(|err| Error::Internal(err.to_string()))?;
    Ok(StatusCode::NO_CONTENT)
}

/// Registers the settings routes with session resolution.
pub fn router(state: AppState) -> Router<AppState> {
    Router::new()
        .route(SETTINGS_PATH, get(list_settings))
        .route(SETTING_PATH, put(put_setting))
        .layer(middleware::from_fn_with_state(
            state,
            crate::auth::resolve_caller,
        ))
}

#[cfg(test)]
#[path = "admin_settings_tests.rs"]
mod tests;
