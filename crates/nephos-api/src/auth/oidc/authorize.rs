//! `GET /api/auth/oidc/{provider}/authorize` — start an authorization-code flow
//! with PKCE and redirect to the provider.

use axum::extract::{Path, State};
use axum::response::Redirect;
use nephos_store::identity_providers;
use nephos_store::secrets::SecretId;
use openidconnect::core::{CoreClient, CoreProviderMetadata};
use openidconnect::{
    ClientId, ClientSecret, CsrfToken, EndpointMaybeSet, EndpointNotSet, EndpointSet, IssuerUrl,
    Nonce, RedirectUrl, Scope,
};
use std::borrow::Cow;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::AppState;
use crate::auth::Error;
use crate::auth::error::ErrorView;

/// A provider client with the authorization, token and userinfo endpoints set.
pub(crate) type OidcClient = CoreClient<
    EndpointSet,
    EndpointNotSet,
    EndpointNotSet,
    EndpointNotSet,
    EndpointSet,
    EndpointMaybeSet,
>;

/// `GET /api/auth/oidc/{provider}/authorize`.
///
/// `provider` is the provider's name or id. Generates a PKCE challenge and a
/// nonce, stores them keyed by a CSRF state, and redirects to the provider's
/// authorization endpoint.
#[utoipa::path(
    get,
    path = "/api/auth/oidc/{provider}/authorize",
    tag = "auth",
    params(("provider" = String, Path, description = "The provider name or id")),
    responses(
        (status = 302, description = "Redirects to the provider's authorization endpoint"),
        (status = 401, description = "Not signed in", body = ErrorView),
        (status = 403, description = "The provider is disabled", body = ErrorView),
        (status = 404, description = "No provider has this name or id", body = ErrorView)
    )
)]
pub async fn authorize(
    State(state): State<AppState>,
    Path(_provider): Path<String>,
) -> Result<Redirect, Error> {
    let pool = state.db().pool();
    let provider_id = parse_provider_id(pool, &_provider).await?;
    let provider = identity_providers::get_provider_or_not_found(pool, provider_id).await?;
    if !provider.enabled {
        return Err(Error::Forbidden);
    }

    let client = oidc_client(&state, pool, &provider).await?;
    let redirect_url = redirect_url(&state)?;

    // PKCE: code verifier → code challenge (S256).
    let (pkce_challenge, pkce_verifier) = openidconnect::PkceCodeChallenge::new_random_sha256();
    let nonce = Nonce::new_random();
    let state_token = CsrfToken::new_random();

    let scopes: Vec<Scope> = provider
        .scopes
        .split_whitespace()
        .map(|scope| Scope::new(scope.to_owned()))
        .collect();

    let state_secret = state_token.secret().to_owned();
    let nonce_value = nonce.clone();
    let (auth_url, _csrf_state, _nonce) = client
        .authorize_url(
            openidconnect::AuthenticationFlow::<
                openidconnect::core::CoreResponseType,
            >::AuthorizationCode,
            move || state_token.clone(),
            move || nonce.clone(),
        )
        .add_scopes(scopes)
        .set_pkce_challenge(pkce_challenge)
        .set_redirect_uri(Cow::Owned(redirect_url.clone()))
        .url();

    let expires_at = OffsetDateTime::now_utc() + time::Duration::minutes(10);
    state
        .auth()
        .store_pending_authorization(
            state_secret,
            provider.id,
            pkce_verifier,
            nonce_value,
            expires_at,
        )
        .await;

    Ok(Redirect::to(auth_url.as_str()))
}

/// Resolves `provider`, which may be a provider name or a UUID id, to a UUID
/// id.
async fn parse_provider_id(pool: &sqlx::PgPool, provider: &str) -> Result<Uuid, Error> {
    if let Ok(id) = Uuid::parse_str(provider) {
        return Ok(id);
    }
    let found = identity_providers::get_provider_by_name(pool, provider).await?;
    match found {
        Some(provider) => Ok(provider.id),
        None => Err(Error::NotFound),
    }
}

/// Builds an OpenID Connect client for `provider`, fetching its discovery
/// document and JSON Web Key Set.
async fn oidc_client(
    state: &AppState,
    pool: &sqlx::PgPool,
    provider: &identity_providers::Provider,
) -> Result<OidcClient, Error> {
    let issuer_url = IssuerUrl::new(provider.issuer_url.clone())
        .map_err(|_| Error::BadRequest("invalid issuer URL".to_string()))?;
    let client_id = ClientId::new(provider.client_id.clone());
    let client_secret = client_secret_plaintext(state, pool, provider.client_secret_id).await?;

    let metadata: CoreProviderMetadata = openidconnect::ProviderMetadata::discover_async(
        issuer_url.clone(),
        &reqwest::Client::new(),
    )
    .await
    .map_err(|error| Error::Internal(error.to_string()))?;
    let token_url = metadata.token_endpoint().cloned().ok_or_else(|| {
        Error::Internal("the provider's discovery document has no token endpoint".to_string())
    })?;

    let client =
        openidconnect::Client::from_provider_metadata(metadata, client_id, Some(client_secret))
            .set_token_uri(token_url);
    Ok::<OidcClient, Error>(client)
}

/// The plaintext client secret for a provider, decrypted from the secrets
/// store (NFR-02).
async fn client_secret_plaintext(
    state: &AppState,
    pool: &sqlx::PgPool,
    secret_id: Uuid,
) -> Result<ClientSecret, Error> {
    let secrets = state
        .secrets()
        .ok_or_else(|| Error::Internal("the secrets store is not configured".to_string()))?;
    let plaintext = secrets
        .get(pool, SecretId::from_uuid(secret_id))
        .await
        .map_err(|error| Error::Internal(error.to_string()))?;
    Ok(ClientSecret::new(
        String::from_utf8_lossy(plaintext.expose()).into_owned(),
    ))
}

/// The redirect URI the provider calls back to: `{public_url}/api/auth/oidc/callback`.
fn redirect_url(state: &AppState) -> Result<RedirectUrl, Error> {
    let public_url = state.public_url().ok_or(Error::BadRequest(
        "NEPHOS_PUBLIC_URL is not configured".to_string(),
    ))?;
    RedirectUrl::new(format!("{public_url}{}", super::OIDC_CALLBACK_PATH))
        .map_err(|_| Error::BadRequest("invalid redirect URL".to_string()))
}
