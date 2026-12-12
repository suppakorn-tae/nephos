//! `GET /api/auth/oidc/callback` — finish an authorization-code flow, validate
//! the ID token, link or just-in-time create a user, reconcile group grants,
//! and start a session.

use axum::extract::{Query, State};
use axum::http::HeaderMap;
use axum::response::Redirect;
use axum_extra::extract::CookieJar;
use nephos_store::identity_providers;
use nephos_store::oidc_project_grants;
use nephos_store::secrets::SecretId;
use nephos_store::users;
use openidconnect::core::{
    CoreGenderClaim, CoreJweContentEncryptionAlgorithm, CoreJwsSigningAlgorithm,
    CoreProviderMetadata,
};
use openidconnect::{
    AuthorizationCode, ClientId, ClientSecret, IdToken, IssuerUrl, RedirectUrl, TokenResponse,
};
use serde::Deserialize;
use std::borrow::Cow;
use uuid::Uuid;

use super::authorize::OidcClient;
use super::group_claims::{GroupClaims, create_user_on_first_login, extract_groups, localized};
use crate::AppState;
use crate::auth::Error;
use crate::auth::error::ErrorView;
use crate::auth::session;

/// Query string of `GET /api/auth/oidc/callback`.
#[derive(Debug, Deserialize)]
pub struct CallbackQuery {
    pub code: Option<String>,
    pub state: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub error_description: Option<String>,
}

/// `GET /api/auth/oidc/callback`.
///
/// Validates the state and the ID token (issuer, audience, subject), then
/// either resumes a linked account, creates one when the provider allows it,
/// or refuses. The account is linked by `(issuer, sub)` only — e-mail is
/// never used to link accounts (AUTH-07). Group claims are read from the
/// verified ID token only after signature/issuer/audience/expiry/nonce
/// verification, and the identity's project grants are reconciled and audited
/// in the same transaction that provisions the user. The transaction commits
/// before the browser session is issued, so grant updates stand even if
/// session issuance fails.
#[utoipa::path(
    get,
    path = "/api/auth/oidc/callback",
    tag = "auth",
    params(
        ("code" = String, Query, description = "The authorization code from the provider"),
        ("state" = String, Query, description = "The CSRF state returned to us"),
        ("error" = Option<String>, Query, description = "An error returned by the provider, if any"),
        ("error_description" = Option<String>, Query, description = "Human-readable description of error, if any")
    ),
    responses(
        (status = 302, description = "Signed in; redirects to the dashboard"),
        (status = 400, description = "The request cannot be used", body = ErrorView),
        (status = 401, description = "Not signed in", body = ErrorView),
        (status = 403, description = "The provider is disabled or JIT creation is not allowed", body = ErrorView)
    )
)]
pub async fn callback(
    State(state): State<AppState>,
    headers: HeaderMap,
    jar: CookieJar,
    Query(query): Query<CallbackQuery>,
) -> Result<(CookieJar, Redirect), Error> {
    if query.error.is_some() {
        return Err(Error::BadRequest(
            "the identity provider refused the sign-in",
        ));
    }
    let code = query.code.ok_or(Error::BadRequest(
        "the provider did not return an authorization code",
    ))?;
    let csrf_state = query
        .state
        .ok_or(Error::BadRequest("the provider did not return a state"))?;
    let pending = state
        .auth()
        .take_pending_authorization(&csrf_state)
        .await
        .ok_or(Error::BadRequest("unknown or expired sign-in state"))?;

    let pool = state.db().pool();
    let provider = identity_providers::get_provider_or_not_found(pool, pending.provider_id).await?;
    if !provider.enabled {
        return Err(Error::Forbidden);
    }
    // Capture the config as of token verification, so provision_user can
    // recheck it under the provider lock against any in-flight change.
    let verified_issuer_url = provider.issuer_url.clone();
    let verified_client_id = provider.client_id.clone();
    let verified_groups_claim = provider.groups_claim.clone();
    let client = oidc_client(&state, pool, &provider).await?;
    let redirect_url = redirect_url(&state)?;

    // Exchange the authorization code for tokens, proving the PKCE challenge.
    let token_response = client
        .exchange_code(AuthorizationCode::new(code))
        .set_pkce_verifier(pending.code_verifier)
        .set_redirect_uri(Cow::Owned(redirect_url))
        .request_async(&reqwest::Client::new())
        .await
        .map_err(|error| Error::Internal(error.to_string()))?;
    let id_token = token_response
        .id_token()
        .ok_or(Error::BadRequest("the provider did not return an ID token"))?;

    // Verify the ID token: signature, issuer, audience and the nonce we sent.
    // Custom claims are used only after this verification passes.
    let verifier = client
        .id_token_verifier()
        .require_issuer_match(true)
        .require_audience_match(true);
    let id_token: IdToken<
        GroupClaims,
        CoreGenderClaim,
        CoreJweContentEncryptionAlgorithm,
        CoreJwsSigningAlgorithm,
    > = id_token
        .to_string()
        .parse()
        .map_err(|error: serde_json::Error| Error::Internal(error.to_string()))?;
    let claims = id_token
        .claims(&verifier, &pending.nonce)
        .map_err(|error| Error::Internal(error.to_string()))?;

    let subject = claims.subject().as_str();
    let issuer = claims.issuer().as_str();
    if issuer != provider.issuer_url {
        return Err(Error::BadRequest(
            "the ID token was issued by a different provider",
        ));
    }

    // Group claims are trusted only now, after verification.
    let groups = extract_groups(claims.additional_claims(), &provider.groups_claim);

    let (user_id, identity_id) = match provision_user(
        pool,
        provider.id,
        &verified_issuer_url,
        &verified_client_id,
        &verified_groups_claim,
        provider.auto_create_users,
        subject,
        localized(claims.given_name()),
        localized(claims.family_name()),
        claims.email().map(|e| e.as_str()),
        groups,
    )
    .await
    {
        Ok(result) => result,
        Err(error) => return Err(error),
    };

    let replace = session::cookie_hash(&jar);
    let cookie = match session::start_oidc(
        &state,
        user_id,
        &headers,
        replace.as_deref(),
        Some(identity_id),
    )
    .await
    {
        Ok(cookie) => cookie,
        Err(Error::NotFound) => return Err(Error::AccountDisabled),
        Err(error) => return Err(error),
    };
    users::record_login(pool, user_id).await?;

    let target = state
        .public_url()
        .map(|url| format!("{url}/"))
        .unwrap_or_else(|| "/".to_owned());
    Ok((jar.add(cookie), Redirect::to(&target)))
}

/// Provisions the user and identity and reconciles the identity's group grants
/// in one transaction, committing before the caller starts a session.
///
/// Locks the provider `FOR NO KEY UPDATE`, rechecks `enabled` and the
/// issuer/client/claim config used to verify the token, then resolves or
/// just-in-time creates the linked identity. Locks the user `FOR NO KEY UPDATE`
/// and rejects a disabled account with 403. Applies the verified groups through
/// the reconciliation store and audits the diff, then commits.
#[allow(clippy::too_many_arguments)]
#[allow(clippy::explicit_auto_deref)]
async fn provision_user(
    pool: &sqlx::PgPool,
    provider_id: Uuid,
    issuer_url: &str,
    client_id: &str,
    groups_claim: &Option<String>,
    auto_create_users: bool,
    subject: &str,
    given_name: &str,
    family_name: &str,
    email: Option<&str>,
    groups: Vec<String>,
) -> Result<(Uuid, Uuid), Error> {
    let mut tx = pool.begin().await?;

    let provider = oidc_project_grants::lock_provider(&mut *tx, provider_id)
        .await
        .map_err(|error| Error::Internal(error.to_string()))?
        .ok_or(Error::NotFound)?;
    if !provider.enabled {
        return Err(Error::Forbidden);
    }
    if provider.issuer_url != issuer_url
        || provider.client_id != client_id
        || provider.groups_claim != *groups_claim
    {
        return Err(Error::BadRequest(
            "the provider configuration changed during sign-in",
        ));
    }

    let (user_id, identity_id) = match oidc_project_grants::find_identity_by_provider_subject_in_tx(
        &mut *tx,
        provider_id,
        subject,
    )
    .await
    .map_err(|error| Error::Internal(error.to_string()))?
    {
        Some(identity) => {
            sqlx::query("update user_identities set last_login_at = now() where id = $1")
                .bind(identity.id)
                .execute(&mut *tx)
                .await?;
            (identity.user_id, identity.id)
        }
        None => {
            if !auto_create_users {
                return Err(Error::Forbidden);
            }
            let user_id =
                create_user_on_first_login(&mut tx, given_name, family_name, subject, email)
                    .await?;
            let identity =
                oidc_project_grants::insert_identity(&mut *tx, user_id, provider_id, subject)
                    .await
                    .map_err(|error| Error::Internal(error.to_string()))?;
            sqlx::query("update user_identities set last_login_at = now() where id = $1")
                .bind(identity.id)
                .execute(&mut *tx)
                .await?;
            (user_id, identity.id)
        }
    };

    let active: Option<Uuid> = sqlx::query_scalar(
        "select id from users where id = $1 and disabled_at is null for no key update",
    )
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await?;
    let _ = active.ok_or(Error::AccountDisabled)?;

    oidc_project_grants::reconcile(&mut *tx, identity_id, &groups)
        .await
        .map_err(|error| Error::Internal(error.to_string()))?;

    tx.commit().await?;
    Ok((user_id, identity_id))
}

/// Builds an OpenID Connect client for `provider`, fetching its discovery
/// document and JSON Web Key Set.
async fn oidc_client(
    state: &AppState,
    pool: &sqlx::PgPool,
    provider: &identity_providers::Provider,
) -> Result<OidcClient, Error> {
    let issuer_url = IssuerUrl::new(provider.issuer_url.clone())
        .map_err(|_| Error::BadRequest("invalid issuer URL"))?;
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
    let public_url = state
        .public_url()
        .ok_or(Error::BadRequest("NEPHOS_PUBLIC_URL is not configured"))?;
    RedirectUrl::new(format!("{public_url}{}", super::OIDC_CALLBACK_PATH))
        .map_err(|_| Error::BadRequest("invalid redirect URL"))
}
