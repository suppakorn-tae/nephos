//! The second half of a password sign-in (AUTH-05, AUTH-06, EP-08, #594).
//!
//! `POST /api/auth/login` answers an enrolled account with `202` and a
//! pending cookie, `__Host-nephos-totp`: a random 32-byte base64url token,
//! host-only (`__Host-` prefix), `Path=/`, `Secure`, `HttpOnly`,
//! `SameSite=Strict`, `Max-Age=300`. Only its SHA-256 — the existing
//! session hash helper ([`super::session::token_hash`]) — reaches the
//! database as the challenge key (NFR-02); the plain token exists only in
//! the browser.
//!
//! `POST /api/auth/login/totp` is the completion: the pending cookie is
//! its credential (a bearer alone answers `403`; pending alone authorises
//! nothing), the body carries exactly one factor — a six-digit TOTP code
//! or a recovery code — and the store's [`users::totp::complete_totp_login`]
//! consumes challenge and factor, replaces the prior session (#560) and
//! records the login in one transaction. The factor itself is judged by
//! the locked verifier callback below: the shared [`LoginLimiter`] is
//! rechecked under the user lock and [`super::totp`] verifies the code
//! (RFC 6238 via `matching_step`) or digests the recovery code.
//!
//! The challenge expires 300 seconds after it was issued and is checked on
//! every use by the store. It is cleared on completion, on a stale
//! challenge and on logout ([`super::login::logout`] cancels it without
//! authenticating it). Challenge and completion answers carry
//! `Cache-Control: no-store`; no credential material is ever logged.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::Json;
use axum::body::Bytes;
use axum::extract::Extension;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum_extra::extract::CookieJar;
use axum_extra::extract::cookie::{Cookie, SameSite};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use nephos_store::users::totp as store_totp;
use serde::Deserialize;
use serde_json::Value;
use time::{Duration, OffsetDateTime};
use utoipa::ToSchema;

use super::error::{Error, ErrorView};
use super::{Caller, UserView, session, totp};
use crate::AppState;

/// Path of `POST /api/auth/login/totp`.
pub const LOGIN_TOTP_PATH: &str = "/api/auth/login/totp";
/// The pending challenge cookie; the `__Host-` prefix is required by EP-08.
pub const PENDING_COOKIE_NAME: &str = "__Host-nephos-totp";
/// The pending challenge lifetime in seconds (AUTH-05).
pub const PENDING_TTL_SECS: i64 = 300;
/// Random bytes in a pending token (256 bits, like a session token).
const PENDING_BYTES: usize = 32;
/// The length of a TOTP seed ([`totp::new_seed`]); a stored seed of any
/// other length is damaged and fails closed with `500`.
const SEED_LEN: usize = 20;
/// Digits in a TOTP code (RFC 4226, six digits per the Nephos contract).
const OTP_DIGITS: usize = 6;

/// Body of `POST /api/auth/login/totp`: exactly one of the two fields.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct TotpLoginRequest {
    /// The six-digit TOTP code, when the authenticator factor is used.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    /// A recovery code, when the recovery factor is used.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recovery_code: Option<String>,
}

/// Body of the `202` challenge answer of `POST /api/auth/login`.
#[derive(Debug, serde::Serialize, ToSchema)]
pub struct TotpRequired {
    /// Always `true`: the password checked out, the factor is next.
    pub totp_required: bool,
    /// How long the pending challenge stays valid, in seconds.
    pub expires_in: u16,
}

/// The SHA-256 of a pending token — the existing session hash helper, so
/// the challenge is keyed exactly like a session (NFR-02).
fn pending_digest_of(value: &str) -> Option<[u8; store_totp::DIGEST_LEN]> {
    session::token_hash(value).try_into().ok()
}

/// A fresh pending token: the cookie value and its digest.
pub(super) fn new_pending_token() -> Option<(String, [u8; store_totp::DIGEST_LEN])> {
    let mut bytes = [0u8; PENDING_BYTES];
    rand::fill(&mut bytes[..]);
    let value = URL_SAFE_NO_PAD.encode(bytes);
    let digest = pending_digest_of(&value)?;
    Some((value, digest))
}

/// The pending cookie that starts the challenge.
pub(super) fn pending_cookie(token: String) -> Cookie<'static> {
    Cookie::build((PENDING_COOKIE_NAME, token))
        .path("/")
        .secure(true)
        .http_only(true)
        .same_site(SameSite::Strict)
        .max_age(Duration::seconds(PENDING_TTL_SECS))
        .build()
}

/// The cookie that ends a pending challenge (completion, stale, logout).
pub(super) fn cleared_pending_cookie() -> Cookie<'static> {
    Cookie::build(PENDING_COOKIE_NAME)
        .path("/")
        .secure(true)
        .http_only(true)
        .same_site(SameSite::Strict)
        .max_age(Duration::ZERO)
        .build()
}

/// The digest of the pending token the request carried, if it carried one.
pub(super) fn pending_digest(jar: &CookieJar) -> Option<[u8; store_totp::DIGEST_LEN]> {
    pending_digest_of(jar.get(PENDING_COOKIE_NAME)?.value())
}

/// A six-digit ASCII TOTP code; anything else is a `400` (code syntax).
fn is_otp_syntax(code: &str) -> bool {
    code.len() == OTP_DIGITS && code.bytes().all(|b| b.is_ascii_digit())
}

/// The `401` a stale or replaced challenge answers with: the pending cookie
/// is cleared, because the challenge it names is gone.
fn stale_response(jar: &CookieJar) -> Response {
    let body = Json(ErrorView {
        error: Error::InvalidCredentials.public_message(),
    });
    (
        StatusCode::UNAUTHORIZED,
        jar.clone().add(cleared_pending_cookie()),
        body,
    )
        .into_response()
}

/// `POST /api/auth/login/totp` — complete a pending password sign-in.
///
/// The pending cookie is the credential: without it a request answers
/// `401`, and a request that carries only a bearer API token answers
/// `403` — a bearer alone never completes a sign-in. The body must carry
/// exactly one factor; malformed, mixed or unknown input answers `400`
/// (auth routes take no credentials in URLs). A wrong or replayed factor
/// answers `401`, a limited one `429` with `Retry-After`, and a stale
/// challenge `401` with the pending cookie cleared.
#[utoipa::path(
    post,
    path = "/api/auth/login/totp",
    tag = "auth",
    request_body = TotpLoginRequest,
    responses(
        (status = 200, description = "Signed in; the answer sets the session cookie", body = UserView),
        (status = 400, description = "The request cannot be used", body = ErrorView),
        (status = 401, description = "The pending sign-in is missing, stale, or the factor is wrong", body = ErrorView),
        (status = 403, description = "Only a bearer token cannot complete a sign-in", body = ErrorView),
        (status = 429, description = "Too many failed attempts; see Retry-After", body = ErrorView),
        (status = 500, description = "The sign-in could not be completed", body = ErrorView)
    )
)]
pub async fn login_totp(
    State(state): State<AppState>,
    headers: HeaderMap,
    jar: CookieJar,
    caller: Option<Extension<Caller>>,
    payload: Bytes,
) -> Result<Response, Error> {
    // Strictly checked input: exactly one string factor, nothing else.
    let parsed: Value = serde_json::from_slice(&payload)
        .map_err(|_| Error::BadRequest("the body must be one JSON object"))?;
    let body: TotpLoginRequest = serde_json::from_value(parsed)
        .map_err(|_| Error::BadRequest("send exactly one of code or recovery_code"))?;
    let (code, recovery_digest) = match (body.code, body.recovery_code) {
        (Some(code), None) => {
            if !is_otp_syntax(&code) {
                return Err(Error::BadRequest("the code must be six digits"));
            }
            (code, None)
        }
        (None, Some(code)) => {
            let digest = totp::recovery_digest(&code)
                .ok_or(Error::BadRequest("the recovery code is not valid"))?;
            let digest: [u8; store_totp::DIGEST_LEN] = digest
                .try_into()
                .map_err(|_| Error::Internal("the recovery digest is malformed".to_owned()))?;
            (code, Some(digest))
        }
        _ => {
            return Err(Error::BadRequest(
                "send exactly one of code or recovery_code",
            ));
        }
    };
    // The pending cookie is the factor endpoint's credential.
    let Some(pending_digest) = pending_digest(&jar) else {
        return Err(if caller.is_some() {
            Error::Forbidden
        } else {
            Error::Unauthorized
        });
    };
    // The seed lives in the encrypted store (NFR-02); without the master
    // key nothing can be verified, and the answer fails closed.
    let Some(secrets) = state.secrets() else {
        return Err(Error::Internal(
            "the TOTP factor is not configured; set NEPHOS_MASTER_KEY_FILE".to_owned(),
        ));
    };
    // The challenge owner, for the shared limiter the verifier rechecks
    // under the user lock. A missing row is stale anyway; the store would
    // answer the same, but the session row needs the user id.
    let pool = state.db().pool();
    let owner: Option<(uuid::Uuid, String)> = sqlx::query_as(
        "select c.user_id, u.username from totp_login_challenges c \
         join users u on u.id = c.user_id where c.token_hash = $1",
    )
    .bind(pending_digest.as_slice())
    .fetch_optional(pool)
    .await
    .map_err(|error| Error::Internal(error.to_string()))?;
    let Some((user_id, username)) = owner else {
        return Ok(stale_response(&jar));
    };
    let address = session::client_ip(&headers);
    let limiter = state.auth().limiter().clone();
    let (token, hash) = session::new_token();
    let new = session::new_session(user_id, &headers, &hash);
    let replace = session::cookie_hash(&jar);
    // A stored seed of any length other than 20 bytes is damaged: the
    // verifier cannot judge it, so it fails closed and the answer is the
    // generic 500 (the flag travels out of the synchronous callback).
    let damaged = Arc::new(AtomicBool::new(false));
    let verifier = Verifier {
        limiter: limiter.clone(),
        username: username.clone(),
        address,
        recovery_digest,
        damaged: Arc::clone(&damaged),
    };
    let outcome = store_totp::complete_totp_login(
        pool,
        secrets,
        &new,
        &pending_digest,
        // The variant tells the store whether to read the seed; the
        // recovery digest itself travels through the verifier.
        if recovery_digest.is_some() {
            store_totp::Factor::Recovery(&code)
        } else {
            store_totp::Factor::Otp(&code)
        },
        replace.as_deref(),
        |attempt: &store_totp::Attempt<'_>| verifier.judge(attempt),
    )
    .await;
    if damaged.load(Ordering::Relaxed) {
        return Err(Error::Internal("the TOTP seed is damaged".to_owned()));
    }
    let outcome = outcome.map_err(|error| Error::Internal(error.to_string()))?;
    match outcome {
        store_totp::CompleteOutcome::SignedIn(user) => {
            // The limiter clears only after a completed sign-in.
            limiter.record_success(&username, address);
            let jar = jar
                .add(session::cookie(token))
                .add(cleared_pending_cookie());
            Ok((
                jar,
                [(header::CACHE_CONTROL, "no-store")],
                Json(UserView::from(&user)),
            )
                .into_response())
        }
        store_totp::CompleteOutcome::Stale => Ok(stale_response(&jar)),
        // One failure was committed; the challenge survives with its
        // pending cookie, so the answer clears nothing.
        store_totp::CompleteOutcome::Invalid => Err(Error::InvalidCredentials),
        store_totp::CompleteOutcome::Throttled { retry_after } => Err(Error::TooManyAttempts {
            retry_after: retry_after.whole_seconds().max(1) as u64,
        }),
    }
}

/// The locked factor verifier: rechecks the shared limiter under the
/// user lock and judges the factor with the API primitives. Never logs.
struct Verifier {
    limiter: super::rate_limit::LoginLimiter,
    username: String,
    address: Option<std::net::IpAddr>,
    recovery_digest: Option<[u8; store_totp::DIGEST_LEN]>,
    damaged: Arc<AtomicBool>,
}

impl Verifier {
    fn judge(&self, attempt: &store_totp::Attempt<'_>) -> store_totp::Verdict {
        use store_totp::Verdict;
        // The shared limiter spans password and factor failures and every
        // fresh challenge (AUTH-05): over the limit, wait.
        if let Some(retry_after) = self.limiter.retry_after(&self.username, self.address) {
            return Verdict::Throttled {
                retry_after: Duration::seconds(retry_after.max(1) as i64),
            };
        }
        match attempt.factor {
            store_totp::Factor::Otp(code) => {
                let Some(seed) = attempt.seed else {
                    return Verdict::Reject;
                };
                let Ok(seed) = <[u8; SEED_LEN]>::try_from(seed) else {
                    // Damaged seed: a storage/crypto failure, not a wrong
                    // code; the handler turns the flag into a generic 500.
                    self.damaged.store(true, Ordering::Relaxed);
                    return Verdict::Reject;
                };
                let now = OffsetDateTime::now_utc().unix_timestamp().max(0) as u64;
                // RFC 6238 over the −1/0/+1 window; the store enforces
                // `step > saved_step` itself (replay protection).
                match totp::matching_step(&seed, code, now, attempt.saved_step) {
                    Some(step) => Verdict::OtpStep(step),
                    None => {
                        self.limiter.record_failure(&self.username, self.address);
                        Verdict::Reject
                    }
                }
            }
            store_totp::Factor::Recovery(_) => match self.recovery_digest {
                // The syntax was checked (400); the digest is the SHA-256
                // of the decoded code bytes, and the store matches it.
                Some(digest) => Verdict::Recovery(digest),
                None => {
                    self.limiter.record_failure(&self.username, self.address);
                    Verdict::Reject
                }
            },
        }
    }
}

#[cfg(test)]
mod tests;
