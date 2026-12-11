//! Browser sessions and the `__Host-nephos` cookie (EP-08, AUTH-01).
//!
//! The cookie carries a random 256-bit token, base64url-encoded. Only its
//! SHA-256 is stored (`sessions.token_hash`), so a database dump does not
//! hand out live sessions; the plain token exists only in the browser and in
//! the request that created it.
//!
//! The cookie is host-only and locked down:
//!
//! ```text
//! Set-Cookie: __Host-nephos=…; Path=/; Secure; HttpOnly; SameSite=Strict; Max-Age=604800
//! ```
//!
//! - the `__Host-` prefix makes a browser refuse it unless it is `Secure`,
//!   has `Path=/` and carries no `Domain`, so a sibling subdomain cannot
//!   overwrite it (EP-06);
//! - `HttpOnly` keeps it away from page scripts;
//! - `SameSite=Strict` plus the panel's single origin (AD-02: no CORS, one
//!   cookie) is the CSRF control: a cross-site request never carries it.
//!
//! Sign-in always mints a fresh token and, when the request already carried a
//! live session, replaces it: a token an attacker slipped in
//! does not survive the sign-in (session fixation).

use std::net::IpAddr;

use axum::http::HeaderMap;
use axum_extra::extract::cookie::{Cookie, CookieJar, SameSite};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use nephos_store::users::{self, NewSession};
use sha2::{Digest as _, Sha256};
use time::{Duration, OffsetDateTime};

use super::error::Error;
use super::{Caller, Credential, tokens};
use crate::AppState;

/// The session cookie; the `__Host-` prefix is required by EP-08.
pub const COOKIE_NAME: &str = "__Host-nephos";

/// How long a session stays valid after sign-in.
///
/// A deliberate engineering choice for a panel that lives on a home network:
/// long enough not to sign in daily, short enough that an unused browser does
/// not stay signed in for months.
pub const SESSION_TTL: Duration = Duration::days(7);

/// The longest `User-Agent` kept with a session.
const MAX_USER_AGENT: usize = 512;

/// The number of random bytes in a token (256 bits, as the architecture
/// says).
pub(super) const TOKEN_BYTES: usize = 32;

/// A fresh session token: the value for the cookie and its hash for the row.
/// Shared with [`super::totp_login`] for completed two-phase sign-ins.
pub(super) fn new_token() -> (String, Vec<u8>) {
    let mut bytes = [0u8; TOKEN_BYTES];
    rand::fill(&mut bytes[..]);
    let token = URL_SAFE_NO_PAD.encode(bytes);
    let hash = token_hash(&token);
    (token, hash)
}

/// The SHA-256 of a session cookie or a personal API token.
pub(crate) fn token_hash(token: &str) -> Vec<u8> {
    Sha256::digest(token.as_bytes()).to_vec()
}

/// The cookie that starts a session.
pub(super) fn cookie(token: String) -> Cookie<'static> {
    Cookie::build((COOKIE_NAME, token))
        .path("/")
        .secure(true)
        .http_only(true)
        .same_site(SameSite::Strict)
        .max_age(SESSION_TTL)
        .build()
}

/// The cookie that ends one.
pub(super) fn cleared_cookie() -> Cookie<'static> {
    Cookie::build(COOKIE_NAME)
        .path("/")
        .secure(true)
        .http_only(true)
        .same_site(SameSite::Strict)
        .max_age(Duration::ZERO)
        .build()
}

/// Where the sign-in came from, for the session row and the audit trail.
///
/// The panel sits behind Caddy (AD-01/AD-02), which appends the client to
/// `X-Forwarded-For`. The value is only used for the rate limiter and the
/// session note, never for authorisation.
pub fn client_ip(headers: &HeaderMap) -> Option<IpAddr> {
    headers
        .get("x-forwarded-for")?
        .to_str()
        .ok()?
        .split(',')
        .next()?
        .trim()
        .parse()
        .ok()
}

/// Trims `value` to at most `MAX_USER_AGENT` bytes.
///
/// If a hard cut at the cap lands inside a multi-byte character, the string
/// is cut at the last character boundary below the cap instead of being kept
/// whole, so the result never exceeds the documented byte cap.
fn trim_user_agent(value: &str) -> &str {
    let mut end = value.len().min(MAX_USER_AGENT);
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    &value[..end]
}

/// The `User-Agent` of the request, trimmed to something storable.
fn user_agent(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get(axum::http::header::USER_AGENT)?.to_str().ok()?;
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(trim_user_agent(trimmed))
}

/// The session row a sign-in is about to insert; shared with
/// [`super::totp_login`], which inserts it in the completion transaction.
pub(super) fn new_session<'a>(
    user_id: uuid::Uuid,
    headers: &'a HeaderMap,
    token_hash: &'a [u8],
) -> NewSession<'a> {
    NewSession {
        token_hash,
        user_id,
        source_ip: client_ip(headers),
        user_agent: user_agent(headers),
        expires_at: OffsetDateTime::now_utc() + SESSION_TTL,
    }
}

/// Starts an OIDC session for `user_id`, linked to `identity_id`.
pub async fn start_oidc(
    state: &AppState,
    user_id: uuid::Uuid,
    headers: &HeaderMap,
    replace: Option<&[u8]>,
    identity_id: Option<uuid::Uuid>,
) -> Result<Cookie<'static>, Error> {
    if let Some(previous) = replace {
        users::delete_session(state.db().pool(), previous).await?;
    }
    let (token, hash) = new_token();
    users::create_session(
        state.db().pool(),
        &new_session(user_id, headers, &hash),
        "oidc",
        identity_id,
    )
    .await?;
    Ok(cookie(token))
}

/// What phase one of the password sign-in decided (#594).
pub(super) enum PasswordStart {
    /// Unenrolled: the session cookie the answer sets.
    Started(Cookie<'static>),
    /// Enrolled: a pending challenge waits for the second factor.
    Challenge,
    /// The recheck under the lock failed; nothing was written.
    Rejected,
}

/// Phase one of the password sign-in (AUTH-05): the store rechecks the
/// verified hash and the enabled account under #560's lock, then starts the
/// normal session (unenrolled) or upserts the pending challenge keyed by
/// `pending_digest` (enrolled). Phase two lives in [`super::totp_login`].
pub(super) async fn begin_password(
    state: &AppState,
    user_id: uuid::Uuid,
    headers: &HeaderMap,
    replace: Option<&[u8]>,
    verified_hash: &str,
    pending_digest: &[u8; users::totp::DIGEST_LEN],
) -> Result<PasswordStart, Error> {
    let (token, hash) = new_token();
    let outcome = users::totp::begin_password_login(
        state.db().pool(),
        &new_session(user_id, headers, &hash),
        verified_hash,
        pending_digest,
        replace,
    )
    .await
    .map_err(|error| Error::Internal(error.to_string()))?;
    Ok(match outcome {
        users::totp::BeginOutcome::SessionStarted => PasswordStart::Started(cookie(token)),
        users::totp::BeginOutcome::ChallengeRequired => PasswordStart::Challenge,
        users::totp::BeginOutcome::Rejected => PasswordStart::Rejected,
    })
}

/// Ends the session named by the request's cookie and returns the cookie that
/// clears it.
///
/// Without a usable cookie this still returns the clearing cookie, so signing
/// out twice is harmless.
pub async fn end(state: &AppState, jar: &CookieJar) -> Result<Cookie<'static>, Error> {
    if let Some(token) = jar.get(COOKIE_NAME) {
        let hash = token_hash(token.value());
        users::delete_session(state.db().pool(), &hash).await?;
    }
    Ok(cleared_cookie())
}

/// The hash of the session token the request carried, if it carried one.
///
/// Sign-in uses it to delete the previous session before starting a new one
/// (session fixation).
pub fn cookie_hash(jar: &CookieJar) -> Option<Vec<u8>> {
    let cookie = jar.get(COOKIE_NAME)?;
    Some(token_hash(cookie.value()))
}

/// Resolves a live browser session or falls back to a personal API token.
/// A failed session lookup leaves the request anonymous.
pub(super) async fn resolve(state: &AppState, headers: &HeaderMap) -> Option<Caller> {
    let Some(hash) = cookie_hash(&CookieJar::from_headers(headers)) else {
        return tokens::bearer_caller(state, headers).await;
    };
    let Some(user) = users::session_user(state.db().pool(), &hash).await.ok()? else {
        return tokens::bearer_caller(state, headers).await;
    };
    if let Err(error) = users::touch_session(state.db().pool(), &hash).await {
        tracing::debug!(error = %error, "could not touch the session");
    }
    Some(Caller {
        user,
        credential: Credential::Session { token_hash: hash },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::login::ME_PATH;
    use crate::auth::test_support::{TestServer, create_user, get_json, request, sign_in};
    use crate::auth::tests::{PASSWORD, assert_token_unauthorized, bearer, create_api_token};
    use crate::auth::tokens::TOKENS_PATH;
    use axum::http::{Method, StatusCode, header};

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for (name, value) in pairs {
            headers.insert(
                axum::http::HeaderName::from_bytes(name.as_bytes()).expect("name"),
                value.parse().expect("value"),
            );
        }
        headers
    }

    #[test]
    fn a_token_is_256_random_bits_and_its_hash_is_32_bytes() {
        let (first, hash) = new_token();
        let (second, _) = new_token();
        assert_ne!(first, second);
        assert_eq!(
            URL_SAFE_NO_PAD.decode(&first).expect("base64").len(),
            TOKEN_BYTES
        );
        assert_eq!(hash.len(), users::TOKEN_HASH_LEN);
        assert_eq!(hash, token_hash(&first));
        assert!(!first.contains('='), "no padding in a cookie value");
    }

    #[test]
    fn the_cookie_is_host_only_and_locked_down() {
        let cookie = cookie("token".to_owned());
        assert_eq!(cookie.name(), COOKIE_NAME);
        assert!(cookie.name().starts_with("__Host-"), "EP-08");
        assert_eq!(cookie.path(), Some("/"));
        assert_eq!(cookie.secure(), Some(true));
        assert_eq!(cookie.http_only(), Some(true));
        assert_eq!(cookie.same_site(), Some(SameSite::Strict));
        assert_eq!(cookie.domain(), None, "a __Host- cookie has no Domain");
        assert_eq!(cookie.max_age(), Some(SESSION_TTL));

        let cleared = cleared_cookie();
        assert_eq!(cleared.max_age(), Some(Duration::ZERO));
        assert_eq!(cleared.same_site(), Some(SameSite::Strict));
    }

    #[test]
    fn the_client_address_comes_from_the_forwarded_header() {
        let forwarded = headers(&[("x-forwarded-for", "10.10.40.5, 10.0.0.1")]);
        assert_eq!(
            client_ip(&forwarded),
            Some("10.10.40.5".parse().expect("ip"))
        );
        assert_eq!(client_ip(&headers(&[])), None);
        assert_eq!(
            client_ip(&headers(&[("x-forwarded-for", "not an ip")])),
            None
        );
    }

    #[test]
    fn a_long_user_agent_is_trimmed() {
        let long = "a".repeat(MAX_USER_AGENT + 100);
        assert_eq!(
            user_agent(&headers(&[("user-agent", &long)]))
                .expect("agent")
                .len(),
            MAX_USER_AGENT
        );
        assert_eq!(user_agent(&headers(&[("user-agent", "  ")])), None);
        assert_eq!(user_agent(&headers(&[])), None);
    }

    #[test]
    fn a_multi_byte_user_agent_is_trimmed_at_a_char_boundary() {
        // "€" is 3 bytes; byte 512 lands inside a character (510 is the last
        // boundary below the cap), so the result stops at 510 bytes instead
        // of being kept whole (600 bytes).
        let long = "€".repeat(200);
        let trimmed = trim_user_agent(&long);
        assert_eq!(trimmed.len(), 170 * 3);
        assert_eq!(trimmed, "€".repeat(170));

        // Under the cap, nothing is cut.
        assert_eq!(trim_user_agent("short"), "short");
    }

    #[tokio::test]
    async fn bearer_expiry_owner_state_transport_and_usage_throttle() {
        let Some(server) = TestServer::start().await else {
            return;
        };
        create_user(&server.state, "tae", PASSWORD, false).await;
        let cookie = sign_in(&server, "tae", PASSWORD).await;
        let (id, token) = create_api_token(&server, &cookie).await;
        let me = ME_PATH;
        assert_eq!(
            get_json(&server, &format!("{me}?token={token}"), None)
                .await
                .status,
            StatusCode::UNAUTHORIZED
        );
        assert_token_unauthorized(&server, &format!("{token} extra")).await;
        assert_token_unauthorized(&server, &format!("nph_{}", "A".repeat(43))).await;
        let mut request = request(Method::GET, TOKENS_PATH, None, Some(&cookie));
        request.headers_mut().insert(
            header::AUTHORIZATION,
            format!("Bearer {token}").parse().expect("header"),
        );
        assert_eq!(server.send(request).await.status, StatusCode::OK);
        let list = || async { get_json(&server, TOKENS_PATH, Some(&cookie)).await.json() };
        assert!(list().await[0]["last_used_at"].is_null());
        let authenticate = || bearer(&server, Method::GET, me, None, &token);
        assert_eq!(authenticate().await.status, StatusCode::OK);
        let last = list().await[0]["last_used_at"].clone();
        assert!(last.is_string());
        assert_eq!(authenticate().await.status, StatusCode::OK);
        assert_eq!(list().await[0]["last_used_at"], last);
        sqlx::query(
            "update api_tokens set last_used_at = now() - interval '1 minute' where id = $1",
        )
        .bind(id)
        .execute(server.pool())
        .await
        .expect("backdate");
        assert_eq!(authenticate().await.status, StatusCode::OK);
        assert_ne!(list().await[0]["last_used_at"], last);
        sqlx::query("update api_tokens set expires_at = now() where id = $1")
            .bind(id)
            .execute(server.pool())
            .await
            .expect("expire");
        assert_token_unauthorized(&server, &token).await;
        sqlx::query("update api_tokens set expires_at = now() + interval '1 day' where id = $1")
            .bind(id)
            .execute(server.pool())
            .await
            .expect("restore expiry");
        sqlx::query("update users set disabled_at = now() where username = 'tae'")
            .execute(server.pool())
            .await
            .expect("disable owner without revoking tokens");
        assert_token_unauthorized(&server, &token).await;
    }
}
