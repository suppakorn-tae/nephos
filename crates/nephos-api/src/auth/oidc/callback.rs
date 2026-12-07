//! `GET /api/auth/oidc/callback` — finish an authorization-code flow, validate
//! the ID token, link or just-in-time create a user, and start a session.

use axum::extract::{Query, State};
use axum::http::HeaderMap;
use axum::response::Redirect;
use axum_extra::extract::CookieJar;
use nephos_store::identity_providers;
use nephos_store::secrets::SecretId;
use nephos_store::users;
use openidconnect::core::{CoreIdTokenClaims, CoreProviderMetadata};
use openidconnect::{
    AuthorizationCode, ClientId, ClientSecret, IssuerUrl, RedirectUrl, TokenResponse,
};
use serde::Deserialize;
use uuid::Uuid;

use super::authorize::OidcClient;
use crate::AppState;
use crate::auth::Error;
use crate::auth::error::ErrorView;
use crate::auth::session;

/// Query string of `GET /api/auth/oidc/callback`.
#[derive(Debug, Deserialize)]
pub struct CallbackQuery {
    /// The authorization code from the provider.
    pub code: Option<String>,
    /// The CSRF state returned to us.
    pub state: Option<String>,
    /// An error returned by the provider, if any.
    #[serde(default)]
    pub error: Option<String>,
    /// Human-readable description of `error`, if any.
    #[serde(default)]
    pub error_description: Option<String>,
}

/// `GET /api/auth/oidc/callback`.
///
/// Validates the state and the ID token (issuer, audience, subject), then
/// either resumes a linked account, creates one when the provider allows it,
/// or refuses. The account is linked by `(issuer, sub)` only — e-mail is
/// never used to link accounts (AUTH-07).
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
        (status = 403, description = "The provider is disabled or just-in-time creation is not allowed", body = ErrorView)
    )
)]
pub async fn callback(
    State(state): State<AppState>,
    headers: HeaderMap,
    jar: CookieJar,
    Query(query): Query<CallbackQuery>,
) -> Result<(CookieJar, Redirect), Error> {
    if query.error.is_some() {
        // The provider refused the sign-in; do not echo its detail.
        return Err(Error::BadRequest(
            "the identity provider refused the sign-in".to_string(),
        ));
    }

    let code = query.code.ok_or(Error::BadRequest(
        "the provider did not return an authorization code".to_string(),
    ))?;
    let csrf_state = query.state.ok_or(Error::BadRequest(
        "the provider did not return a state".to_string(),
    ))?;
    let pending = state
        .auth()
        .take_pending_authorization(&csrf_state)
        .await
        .ok_or(Error::BadRequest(
            "unknown or expired sign-in state".to_string(),
        ))?;

    let pool = state.db().pool();
    let provider = identity_providers::get_provider_or_not_found(pool, pending.provider_id).await?;
    if !provider.enabled {
        return Err(Error::Forbidden);
    }

    let client = oidc_client(&state, pool, &provider).await?;
    let redirect_url = redirect_url(&state)?;

    // Exchange the authorization code for tokens, proving the PKCE challenge.
    // The token endpoint is guaranteed by the provider's discovery document.
    let token_request = client.exchange_code(AuthorizationCode::new(code));
    let token_response = token_request
        .set_pkce_verifier(pending.code_verifier)
        .set_redirect_uri(std::borrow::Cow::Owned(redirect_url))
        .request_async(&reqwest::Client::new())
        .await
        .map_err(|error| Error::Internal(error.to_string()))?;

    let id_token = token_response.id_token().ok_or(Error::BadRequest(
        "the provider did not return an ID token".to_string(),
    ))?;

    // Verify the ID token: signature, issuer, audience and the nonce we sent.
    let verifier = client
        .id_token_verifier()
        .require_issuer_match(true)
        .require_audience_match(true);
    let claims = id_token
        .claims(&verifier, &pending.nonce)
        .map_err(|error| Error::Internal(error.to_string()))?;

    let subject = claims.subject().as_str();
    let issuer = claims.issuer().as_str();
    if issuer != provider.issuer_url {
        return Err(Error::BadRequest(
            "the ID token was issued by a different provider".to_string(),
        ));
    }

    // Link by (provider, subject) only — never by e-mail (AUTH-07).
    let identity =
        identity_providers::find_identity_by_provider_subject(pool, provider.id, subject).await?;

    let (user_id, identity_id) = match identity {
        Some(identity) => {
            identity_providers::touch_identity(pool, identity.id).await?;
            (identity.user_id, Some(identity.id))
        }
        None => {
            if !provider.auto_create_users {
                return Err(Error::Forbidden);
            }
            let user_id = create_user_on_first_login(pool, &provider, claims).await?;
            let identity =
                identity_providers::create_identity(pool, user_id, provider.id, subject).await?;
            identity_providers::touch_identity(pool, identity.id).await?;
            (user_id, Some(identity.id))
        }
    };

    let replace = session::cookie_hash(&jar);
    let cookie =
        session::start_oidc(&state, user_id, &headers, replace.as_deref(), identity_id).await?;
    users::record_login(pool, user_id).await?;

    let target = state
        .public_url()
        .map(|url| format!("{url}/"))
        .unwrap_or_else(|| "/".to_owned());
    Ok((jar.add(cookie), Redirect::to(&target)))
}

/// Creates a just-in-time user for a first OIDC login (AUTH-03). The user is
/// named from the ID token's `given_name`/`family_name`, falling back to the
/// subject, and gets a unique username derived from the subject.
async fn create_user_on_first_login(
    pool: &sqlx::PgPool,
    _provider: &identity_providers::Provider,
    claims: &CoreIdTokenClaims,
) -> Result<Uuid, Error> {
    use nephos_store::users::NewUser;

    let given_name = claims
        .given_name()
        .and_then(|lc| lc.get(None))
        .map(|s| s.as_str())
        .unwrap_or("")
        .trim();
    let family_name = claims
        .family_name()
        .and_then(|lc| lc.get(None))
        .map(|s| s.as_str())
        .unwrap_or("")
        .trim();
    let subject = claims.subject().as_str();

    let first_name = if !given_name.is_empty() {
        given_name.to_owned()
    } else {
        "OIDC User".to_owned()
    };
    let last_name = if !family_name.is_empty() {
        family_name.to_owned()
    } else {
        subject.to_owned()
    };

    // A username derived from the subject, lower-cased and sanitized, made
    // unique.
    let base: String = subject
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let base = base.trim_matches('-');
    let base = if base.is_empty()
        || !base
            .as_bytes()
            .first()
            .is_some_and(|b| b.is_ascii_lowercase())
    {
        format!("u{base}")
    } else {
        base.to_owned()
    };
    let username = unique_username(pool, &base).await?;

    // The e-mail is stored as a contact address only; it is never used to
    // link accounts (AUTH-07).
    let email = claims.email().map(|e| e.as_str()).map(str::to_owned);

    let user = users::create(
        pool,
        None,
        &NewUser {
            username,
            first_name,
            last_name,
            email,
            is_admin: false,
            password_hash: None, // OIDC-only account: no local password
            must_change: false,
        },
    )
    .await?;
    Ok(user.id)
}

/// A username derived from `base` that does not already exist, appending
/// `-1`, `-2`, … as needed.
async fn unique_username(pool: &sqlx::PgPool, base: &str) -> Result<String, Error> {
    use nephos_store::users::{self, valid_username};

    let mut attempt = 0usize;
    loop {
        let candidate = if attempt == 0 {
            base.to_owned()
        } else {
            format!("{base}-{attempt}")
        };
        if valid_username(&candidate) && users::find_by_username(pool, &candidate).await?.is_none()
        {
            return Ok(candidate);
        }
        attempt += 1;
        if attempt > 1000 {
            return Err(Error::Internal("could not allocate a username".to_string()));
        }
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
