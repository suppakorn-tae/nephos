//! `GET|POST|PATCH|DELETE /api/auth/providers` — administrator CRUD for
//! OpenID Connect providers (AUTH-02, AUTH-04).
//!
//! The client secret is never stored in plaintext: it is handed to the
//! encrypted [`crate::AppState::secrets`] store and the provider row keeps
//! only a reference (`client_secret_id`, NFR-02).

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use nephos_store::identity_providers;
use nephos_store::secrets::SecretId;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::AppState;
use crate::auth::error::ErrorView;
use crate::auth::{Caller, Error};

/// Default scopes when none are given (OpenID Connect core + profile).
const DEFAULT_SCOPES: &str = "openid profile email";

/// Body of `POST /api/auth/providers`.
#[derive(Debug, Deserialize, ToSchema)]
pub struct CreateProviderRequest {
    /// Unique, human-facing name.
    pub name: String,
    /// The OpenID Connect issuer URL (the discovery document's host).
    pub issuer_url: String,
    /// The OAuth 2.0 client id.
    pub client_id: String,
    /// The client secret, in plaintext. It is encrypted and stored in the
    /// secrets table; it is never returned again.
    pub client_secret: String,
    /// Scopes to request, e.g. `openid profile email`.
    #[serde(default = "default_scopes")]
    pub scopes: String,
    /// Optional claim read for the user's groups (ACC-03).
    #[serde(default)]
    pub groups_claim: Option<String>,
    /// Whether signing in may create a user on first login (AUTH-03).
    #[serde(default)]
    pub auto_create_users: bool,
    /// Whether signing in through this provider is allowed (AUTH-04).
    #[serde(default = "default_true")]
    pub enabled: bool,
}

/// Body of `PATCH /api/auth/providers/{id}`; every field is optional.
#[derive(Debug, Deserialize, ToSchema)]
pub struct UpdateProviderRequest {
    /// New name.
    #[serde(default)]
    pub name: Option<String>,
    /// New issuer URL.
    #[serde(default)]
    pub issuer_url: Option<String>,
    /// New client id.
    #[serde(default)]
    pub client_id: Option<String>,
    /// New client secret, in plaintext. Given, it replaces the stored secret.
    #[serde(default)]
    pub client_secret: Option<String>,
    /// New scopes.
    #[serde(default)]
    pub scopes: Option<String>,
    /// New groups claim: omitted keeps the stored claim, JSON `null` clears
    /// it, and a string sets it. Omission and null are distinct.
    #[serde(default)]
    #[serde(deserialize_with = "deserialize_groups_claim")]
    pub groups_claim: Option<Option<String>>,
    /// New auto-create-users flag.
    #[serde(default)]
    pub auto_create_users: Option<bool>,
    /// New enabled flag.
    #[serde(default)]
    pub enabled: Option<bool>,
}

/// A provider as the API returns it. The client secret itself is never
/// included (NFR-02).
#[derive(Debug, Serialize, ToSchema)]
pub struct ProviderView {
    /// Permanent id (UUIDv7, AD-09).
    pub id: Uuid,
    /// Unique, human-facing name.
    pub name: String,
    /// The OpenID Connect issuer URL.
    pub issuer_url: String,
    /// The OAuth 2.0 client id.
    pub client_id: String,
    /// Id of the `secrets` row holding the client secret.
    pub client_secret_id: Uuid,
    /// Scopes to request.
    pub scopes: String,
    /// Optional groups claim.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub groups_claim: Option<String>,
    /// Whether just-in-time user creation is allowed.
    pub auto_create_users: bool,
    /// Whether sign-ins through this provider are allowed.
    pub enabled: bool,
    /// When the provider was created, in UTC.
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
}

impl From<&identity_providers::Provider> for ProviderView {
    fn from(provider: &identity_providers::Provider) -> Self {
        Self {
            id: provider.id,
            name: provider.name.clone(),
            issuer_url: provider.issuer_url.clone(),
            client_id: provider.client_id.clone(),
            client_secret_id: provider.client_secret_id,
            scopes: provider.scopes.clone(),
            groups_claim: provider.groups_claim.clone(),
            auto_create_users: provider.auto_create_users,
            enabled: provider.enabled,
            created_at: provider.created_at,
        }
    }
}

/// `GET /api/auth/providers` — every provider, ordered by name.
#[utoipa::path(
    get,
    path = "/api/auth/providers",
    tag = "auth",
    responses(
        (status = 200, description = "Every configured provider", body = Vec<ProviderView>),
        (status = 401, description = "Not signed in", body = ErrorView),
        (status = 403, description = "Not an administrator", body = ErrorView)
    )
)]
pub async fn list_providers(
    State(state): State<AppState>,
    caller: Caller,
) -> Result<Json<Vec<ProviderView>>, Error> {
    caller.require_admin()?;
    let providers = identity_providers::list_providers(state.db().pool()).await?;
    Ok(Json(providers.iter().map(ProviderView::from).collect()))
}

/// `POST /api/auth/providers` — create a provider.
///
/// The client secret is encrypted and stored (NFR-02) before the provider
/// row is created, so the row always references a real secret.
#[utoipa::path(
    post,
    path = "/api/auth/providers",
    tag = "auth",
    request_body = CreateProviderRequest,
    responses(
        (status = 201, description = "The provider was created", body = ProviderView),
        (status = 400, description = "The request cannot be used", body = ErrorView),
        (status = 401, description = "Not signed in", body = ErrorView),
        (status = 403, description = "Not an administrator", body = ErrorView),
        (status = 409, description = "The name or issuer URL is taken", body = ErrorView)
    )
)]
pub async fn create_provider(
    State(state): State<AppState>,
    caller: Caller,
    Json(body): Json<CreateProviderRequest>,
) -> Result<(StatusCode, Json<ProviderView>), Error> {
    caller.require_admin()?;
    let secrets = state
        .secrets()
        .ok_or_else(|| Error::Internal("the secrets store is not configured".to_string()))?;

    let pool = state.db().pool();
    let secret_id = secrets
        .put(pool, "oidc", body.client_secret.as_bytes())
        .await
        .map_err(|error| Error::Internal(error.to_string()))?;

    let provider = identity_providers::create_provider(
        pool,
        &identity_providers::NewProvider {
            name: body.name,
            issuer_url: body.issuer_url,
            client_id: body.client_id,
            client_secret_id: secret_id,
            scopes: body.scopes,
            groups_claim: body.groups_claim,
            auto_create_users: body.auto_create_users,
            enabled: body.enabled,
        },
    )
    .await?;
    Ok((StatusCode::CREATED, Json(ProviderView::from(&provider))))
}

/// `PATCH /api/auth/providers/{id}` — edit a provider.
#[utoipa::path(
    patch,
    path = "/api/auth/providers/{id}",
    tag = "auth",
    params(("id" = Uuid, Path, description = "The provider's id")),
    request_body = UpdateProviderRequest,
    responses(
        (status = 200, description = "The updated provider", body = ProviderView),
        (status = 400, description = "The request changes nothing", body = ErrorView),
        (status = 401, description = "Not signed in", body = ErrorView),
        (status = 403, description = "Not an administrator", body = ErrorView),
        (status = 404, description = "No provider has this id", body = ErrorView),
        (status = 409, description = "The name or issuer URL is taken", body = ErrorView)
    )
)]
pub async fn update_provider(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<Uuid>,
    Json(body): Json<UpdateProviderRequest>,
) -> Result<Json<ProviderView>, Error> {
    caller.require_admin()?;
    if body.name.is_none()
        && body.issuer_url.is_none()
        && body.client_id.is_none()
        && body.client_secret.is_none()
        && body.scopes.is_none()
        && body.groups_claim.is_none()
        && body.auto_create_users.is_none()
        && body.enabled.is_none()
    {
        return Err(Error::BadRequest("the request changes nothing"));
    }

    let pool = state.db().pool();
    let secrets = state
        .secrets()
        .ok_or_else(|| Error::Internal("the secrets store is not configured".to_string()))?;
    let current = identity_providers::get_provider_or_not_found(pool, id).await?;

    let client_secret_id = match &body.client_secret {
        Some(secret) => {
            // Rotate: store the new secret under a fresh row.
            secrets
                .put(pool, "oidc", secret.as_bytes())
                .await
                .map_err(|error| Error::Internal(error.to_string()))?
        }
        None => SecretId::from_uuid(current.client_secret_id),
    };

    let change = identity_providers::ProviderChange {
        name: body.name.unwrap_or(current.name),
        issuer_url: body.issuer_url.unwrap_or(current.issuer_url),
        client_id: body.client_id.unwrap_or(current.client_id),
        client_secret_id,
        scopes: body.scopes.unwrap_or(current.scopes),
        groups_claim: match body.groups_claim {
            None => current.groups_claim,
            Some(None) => None,
            Some(Some(value)) => Some(value),
        },
        auto_create_users: body.auto_create_users.unwrap_or(current.auto_create_users),
        enabled: body.enabled.unwrap_or(current.enabled),
    };
    let updated = identity_providers::update_provider(pool, id, &change).await?;
    Ok(Json(ProviderView::from(&updated)))
}

/// `DELETE /api/auth/providers/{id}` — delete a provider.
///
/// Idempotent: deleting an absent provider is a success. A provider still
/// referenced by linked identities is refused (the foreign key is `on delete
/// restrict`).
#[utoipa::path(
    delete,
    path = "/api/auth/providers/{id}",
    tag = "auth",
    params(("id" = Uuid, Path, description = "The provider's id")),
    responses(
        (status = 204, description = "The provider was deleted"),
        (status = 401, description = "Not signed in", body = ErrorView),
        (status = 403, description = "Not an administrator", body = ErrorView),
        (status = 404, description = "No provider has this id", body = ErrorView),
        (status = 409, description = "The provider is still in use", body = ErrorView)
    )
)]
pub async fn delete_provider(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, Error> {
    caller.require_admin()?;
    identity_providers::delete_provider(state.db().pool(), id).await?;
    Ok(StatusCode::NO_CONTENT)
}

fn default_scopes() -> String {
    DEFAULT_SCOPES.to_owned()
}

fn default_true() -> bool {
    true
}

/// Decodes `groups_claim` so omission, explicit null and a string are
/// distinct: omission keeps the stored claim, JSON `null` clears it, and a
/// string sets it. Any other type is rejected.
fn deserialize_groups_claim<'de, D>(deserializer: D) -> Result<Option<Option<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct GroupsClaimVisitor;

    impl<'de> serde::de::Visitor<'de> for GroupsClaimVisitor {
        type Value = Option<Option<String>>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a string or null")
        }

        fn visit_none<E>(self) -> Result<Self::Value, E> {
            // JSON `null`: an explicit clear of the stored claim.
            Ok(Some(None))
        }

        fn visit_some<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
        where
            D: serde::Deserializer<'de>,
        {
            Ok(Some(Some(String::deserialize(deserializer)?)))
        }
    }

    deserializer.deserialize_option(GroupsClaimVisitor)
}

#[cfg(test)]
mod providers_tests;
