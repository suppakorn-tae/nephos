//! Profile security: status, enrolment, confirmation and disable of the
//! caller's own TOTP factor (#599; AUTH-04..07, EP-08, NFR-02).
//!
//! | Route | Body | Success |
//! |---|---|---|
//! | `GET /api/profile/security/totp` | — | `200 {available, enabled}` for any live browser session, hybrid OIDC included |
//! | `POST .../enrol` | `{password}` | `201 {otpauth_uri, expires_in: 600}`, `no-store`; restarting replaces the pending seed |
//! | `POST .../confirm` | `{code}` | `200 {recovery_codes}`, `no-store`; the session rotates to a verified one, others end |
//! | `POST .../disable` | `{password, code}` | `204`; the cookie clears and every session and token is revoked |
//!
//! Mutations recheck the live local-password session in the store under #560's lock (OIDC-only accounts and non-password sessions: `403`); the shared limiter is rechecked UNDER that lock before a factor is judged, and the enrolment caps at five failed codes (`429` until expiry). Storage/crypto faults answer a generic `500` (logged, never returned). The URI and recovery codes are shown once with `no-store`; only the ciphertext seed and SHA-256 digests are stored, and the accepted step is saved in the commit, so replays fail. Recovery codes cannot self-disable (Tae's decision).

use std::sync::atomic::{AtomicBool, Ordering};

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use axum_extra::extract::CookieJar;
use nephos_store::users::{self, totp as store_totp};
use serde::Deserialize;
use serde_json::Value;
use time::{Duration, OffsetDateTime};
use utoipa::ToSchema;

use super::{
    Caller,
    error::{Error, ErrorView},
    password, session, totp,
};
use super::{rate_limit::LoginLimiter, tokens::BrowserSession};
use crate::AppState;

/// Bytes in a TOTP seed; a stored seed of another length is damaged.
const SEED_LEN: usize = 20;
/// Digits in a TOTP code (RFC 4226, six digits per the Nephos contract).
const OTP_DIGITS: usize = 6;
/// The enrolment window in seconds (AUTH-05: ten minutes).
const ENROLMENT_TTL_SECS: u16 = 600;

/// The four profile security routes, merged into [`super::router`].
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/profile/security/totp", get(totp_status))
        .route("/api/profile/security/totp/enrol", post(enrol_totp))
        .route("/api/profile/security/totp/confirm", post(confirm_totp))
        .route("/api/profile/security/totp/disable", post(disable_totp))
}

#[derive(Debug, serde::Serialize, ToSchema)]
pub struct TotpStatusView {
    /// A local password exists: the account can enrol.
    pub available: bool,
    /// An active encrypted seed is linked: the factor is on.
    pub enabled: bool,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct EnrolTotpRequest {
    /// The password in use now.
    pub password: String,
}

#[derive(Debug, serde::Serialize, ToSchema)]
pub struct EnrolTotpResponse {
    /// The `otpauth://` URI an authenticator scans; shown once per start.
    pub otpauth_uri: String,
    /// The enrolment window in seconds: always 600.
    pub expires_in: u16,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ConfirmTotpRequest {
    /// The six-digit code from the authenticator app.
    pub code: String,
}

#[derive(Debug, serde::Serialize, ToSchema)]
pub struct ConfirmTotpResponse {
    /// Ten independent recovery codes, shown once after the commit.
    pub recovery_codes: Vec<String>,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct DisableTotpRequest {
    /// The password in use now.
    pub password: String,
    /// A fresh six-digit authenticator code; a recovery code cannot disable.
    pub code: String,
}

/// Parses one JSON object into the strict shape of `T`; `400` otherwise.
fn parse<T: serde::de::DeserializeOwned>(payload: &Bytes) -> Result<T, Error> {
    let value: Value = serde_json::from_slice(payload)
        .map_err(|_| Error::BadRequest("the body must be one JSON object"))?;
    serde_json::from_value(value)
        .map_err(|_| Error::BadRequest("the body does not match the request schema"))
}

fn internal(error: impl std::fmt::Display) -> Error {
    Error::Internal(error.to_string())
}

/// The mutation gate shared by the three mutations (#599): the account must
/// have a local password and the session must be a password session (both
/// `403` otherwise); the store rechecks the live session under the lock.
async fn mutation_gate(
    state: &AppState,
    session: &BrowserSession,
) -> Result<users::PasswordCredential, Error> {
    let credential = users::password_credential(state.db().pool(), session.user_id)
        .await
        .map_err(internal)?
        .ok_or(Error::Forbidden)?;
    let password_session: bool = sqlx::query_scalar(
        "select exists (select 1 from sessions \
         where user_id = $1 and token_hash = $2 and method = 'password')",
    )
    .bind(session.user_id)
    .bind(&session.token_hash)
    .fetch_one(state.db().pool())
    .await
    .map_err(internal)?;
    if !password_session {
        return Err(Error::Forbidden);
    }
    Ok(credential)
}

/// Whether the submitted factor is a six-digit TOTP code; else `400`.
fn is_otp_code(code: &str) -> bool {
    code.len() == OTP_DIGITS && code.bytes().all(|byte| byte.is_ascii_digit())
}

/// The locked factor verifier for the profile mutations: the store calls it under #560's lock, so the limiter is rechecked FIRST, then the factor judged; a wrong code records a failure. Never logs.
struct Verifier {
    limiter: LoginLimiter,
    username: String,
    address: Option<std::net::IpAddr>,
    damaged: AtomicBool,
}

impl Verifier {
    fn fail(&self) -> store_totp::Verdict {
        self.limiter.record_failure(&self.username, self.address);
        store_totp::Verdict::Reject
    }

    fn judge(&self, attempt: &store_totp::Attempt<'_>) -> store_totp::Verdict {
        use store_totp::Verdict;
        if let Some(retry_after) = self.limiter.retry_after(&self.username, self.address) {
            return Verdict::Throttled {
                retry_after: Duration::seconds(retry_after.max(1) as i64),
            };
        }
        // The profile routes only send a fresh OTP code (Tae's decision).
        let store_totp::Factor::Otp(code) = attempt.factor else {
            return self.fail();
        };
        let Some(seed) = attempt.seed else {
            return self.fail();
        };
        let Ok(seed) = <[u8; SEED_LEN]>::try_from(seed) else {
            // Damaged seed: a storage/crypto failure, not a wrong code.
            self.damaged.store(true, Ordering::Release);
            return Verdict::Reject;
        };
        let now = OffsetDateTime::now_utc().unix_timestamp().max(0) as u64;
        // The store saves the accepted step in the commit, so replays fail.
        match totp::matching_step(&seed, code, now, attempt.saved_step) {
            Some(step) => Verdict::OtpStep(step),
            None => self.fail(),
        }
    }
}

/// `GET /api/profile/security/totp` — the caller's own TOTP status.
#[utoipa::path(
    get, path = "/api/profile/security/totp", tag = "auth", operation_id = "totp_status", responses((status = 200, description = "The account's TOTP status; no seed material", body = TotpStatusView), (status = 401, description = "Not signed in", body = ErrorView), (status = 403, description = "A bearer token cannot read this", body = ErrorView))
)]
pub async fn totp_status(
    State(state): State<AppState>,
    session: BrowserSession,
) -> Result<Json<TotpStatusView>, Error> {
    let status = store_totp::totp_status(state.db().pool(), session.user_id)
        .await
        .map_err(internal)?;
    Ok(Json(TotpStatusView {
        available: status.available,
        enabled: status.enabled,
    }))
}

/// `POST /api/profile/security/totp/enrol` — start the enrolment.
#[utoipa::path(
    post, path = "/api/profile/security/totp/enrol", tag = "auth", operation_id = "enrol_totp", request_body = EnrolTotpRequest, responses((status = 201, description = "The pending enrolment is bound to this session; the URI is shown once and any prior pending seed was replaced", body = EnrolTotpResponse), (status = 400, description = "The body is not one JSON object with the current password", body = ErrorView), (status = 401, description = "The password is wrong or the session no longer qualifies", body = ErrorView), (status = 403, description = "A bearer token, an OIDC-only account or a non-password session", body = ErrorView), (status = 409, description = "The factor is already enabled or the password must change", body = ErrorView), (status = 429, description = "Too many attempts; see Retry-After", body = ErrorView))
)]
pub async fn enrol_totp(
    State(state): State<AppState>,
    caller: Caller,
    session: BrowserSession,
    headers: HeaderMap,
    payload: Bytes,
) -> Result<Response, Error> {
    let body: EnrolTotpRequest = parse(&payload)?;
    let credential = mutation_gate(&state, &session).await?;
    if credential.must_change {
        return Err(Error::Conflict("change the password before enrolling"));
    }
    let address = session::client_ip(&headers);
    let limiter = state.auth().limiter();
    if let Some(retry_after) = limiter.retry_after(&caller.user.username, address) {
        return Err(Error::TooManyAttempts { retry_after });
    }
    if !password::verify(&credential.hash, &body.password) {
        limiter.record_failure(&caller.user.username, address);
        return Err(Error::InvalidCredentials);
    }
    let secrets = state
        .secrets()
        .ok_or_else(|| Error::Internal("no secret store is configured".to_owned()))?;
    // A fresh 20-byte OS-random seed per start; the URI is shown once here.
    let seed = totp::new_seed();
    let uri = totp::otpauth_uri(&caller.user.username, &seed);
    let outcome = store_totp::begin_totp_enrolment(
        state.db().pool(),
        session.user_id,
        &session.token_hash,
        &credential.hash,
        secrets,
        &seed,
    )
    .await
    .map_err(internal)?;
    if matches!(outcome, store_totp::BeginEnrolmentOutcome::Started) {
        let body = Json(EnrolTotpResponse {
            otpauth_uri: uri,
            expires_in: ENROLMENT_TTL_SECS,
        });
        let no_store = [(header::CACHE_CONTROL, "no-store")];
        return Ok((StatusCode::CREATED, no_store, body).into_response());
    }
    // The lock refused the recheck: already-enabled is the documented 409; a session or credential that
    // moved is 401.
    let Ok(status) = store_totp::totp_status(state.db().pool(), session.user_id).await else {
        return Err(Error::Unauthorized);
    };
    if status.enabled {
        return Err(Error::Conflict("the authenticator is already enabled"));
    }
    Err(Error::Unauthorized)
}

/// `POST /api/profile/security/totp/confirm` — activate the factor.
#[utoipa::path(
    post, path = "/api/profile/security/totp/confirm", tag = "auth", operation_id = "confirm_totp", request_body = ConfirmTotpRequest, responses((status = 200, description = "The factor is active; the ten recovery codes are shown once and the session rotated to a verified one", body = ConfirmTotpResponse), (status = 400, description = "The body is not one JSON object with the six-digit code", body = ErrorView), (status = 401, description = "The code is wrong or replayed", body = ErrorView), (status = 403, description = "A bearer token, an OIDC-only account or a non-password session", body = ErrorView), (status = 409, description = "The factor is already enabled, or the enrolment is missing, stale or expired", body = ErrorView), (status = 429, description = "Five failed code submissions; see Retry-After", body = ErrorView))
)]
pub async fn confirm_totp(
    State(state): State<AppState>,
    caller: Caller,
    session: BrowserSession,
    headers: HeaderMap,
    payload: Bytes,
) -> Result<Response, Error> {
    use store_totp::ConfirmEnrolmentOutcome as Outcome;
    let body: ConfirmTotpRequest = parse(&payload)?;
    if !is_otp_code(&body.code) {
        return Err(Error::BadRequest("the code must be six digits"));
    }
    mutation_gate(&state, &session).await?;
    let secrets = state
        .secrets()
        .ok_or_else(|| Error::Internal("no secret store is configured".to_owned()))?;
    // The ten codes exist only in this answer and in their SHA-256 digests.
    let codes = totp::new_recovery_codes();
    let mut digests = [[0u8; store_totp::DIGEST_LEN]; totp::RECOVERY_CODE_COUNT];
    for (slot, code) in digests.iter_mut().zip(&codes) {
        let digest = totp::recovery_digest(code)
            .ok_or_else(|| Error::Internal("recovery code digest failed".to_owned()))?;
        *slot = digest
            .try_into()
            .map_err(|_| Error::Internal("recovery digest has the wrong length".to_owned()))?;
    }
    let address = session::client_ip(&headers);
    // The confirmed session: a fresh token the store inserts; the enrolment
    // session is replaced and the other credentials end.
    let (token, token_hash) = session::new_token();
    let new = session::new_session(session.user_id, &headers, &token_hash);
    let verifier = Verifier {
        limiter: state.auth().limiter().clone(),
        username: caller.user.username.clone(),
        address,
        damaged: AtomicBool::new(false),
    };
    let outcome = store_totp::confirm_totp_enrolment(
        state.db().pool(),
        secrets,
        session.user_id,
        &session.token_hash,
        &new,
        &digests,
        store_totp::Factor::Otp(&body.code),
        |attempt| verifier.judge(attempt),
    )
    .await
    .map_err(internal)?;
    if verifier.damaged.load(Ordering::Relaxed) {
        return Err(Error::Internal("the TOTP seed is damaged".to_owned()));
    }
    match outcome {
        Outcome::Enrolled(_) => {
            state
                .auth()
                .limiter()
                .record_success(&caller.user.username, address);
            let jar = CookieJar::new().add(session::cookie(token));
            let body = Json(ConfirmTotpResponse {
                recovery_codes: codes,
            });
            Ok((jar, [(header::CACHE_CONTROL, "no-store")], body).into_response())
        }
        Outcome::Stale => Err(Error::Conflict(
            "the enrolment is missing, stale or expired",
        )),
        Outcome::AlreadyEnabled => Err(Error::Conflict("the authenticator is already enabled")),
        Outcome::Invalid => Err(Error::InvalidCredentials),
        Outcome::Throttled { retry_after } => Err(Error::TooManyAttempts {
            retry_after: retry_after.whole_seconds().max(1) as u64,
        }),
    }
}

/// `POST /api/profile/security/totp/disable` — remove the caller's factor.
#[utoipa::path(
    post, path = "/api/profile/security/totp/disable", tag = "auth", operation_id = "disable_totp", request_body = DisableTotpRequest, responses((status = 204, description = "The factor is off; the cookie is cleared and every session and token is revoked"), (status = 400, description = "The body is not one JSON object with the password and a fresh code", body = ErrorView), (status = 401, description = "The password is wrong, or the code is wrong or replayed", body = ErrorView), (status = 403, description = "A bearer token, an OIDC-only account or a non-password session", body = ErrorView), (status = 409, description = "The authenticator is not enabled", body = ErrorView), (status = 429, description = "Too many attempts; see Retry-After", body = ErrorView))
)]
pub async fn disable_totp(
    State(state): State<AppState>,
    caller: Caller,
    session: BrowserSession,
    headers: HeaderMap,
    payload: Bytes,
) -> Result<Response, Error> {
    use store_totp::DisableOutcome as Outcome;
    let body: DisableTotpRequest = parse(&payload)?;
    if !is_otp_code(&body.code) {
        return Err(Error::BadRequest("the code must be six digits"));
    }
    let credential = mutation_gate(&state, &session).await?;
    let address = session::client_ip(&headers);
    let limiter = state.auth().limiter();
    if !password::verify(&credential.hash, &body.password) {
        limiter.record_failure(&caller.user.username, address);
        return Err(Error::InvalidCredentials);
    }
    let secrets = state
        .secrets()
        .ok_or_else(|| Error::Internal("no secret store is configured".to_owned()))?;
    let verifier = Verifier {
        limiter: limiter.clone(),
        username: caller.user.username.clone(),
        address,
        damaged: AtomicBool::new(false),
    };
    let outcome = store_totp::disable_totp(
        state.db().pool(),
        secrets,
        session.user_id,
        &session.token_hash,
        &credential.hash,
        store_totp::Factor::Otp(&body.code),
        |attempt| verifier.judge(attempt),
    )
    .await
    .map_err(internal)?;
    if verifier.damaged.load(Ordering::Relaxed) {
        return Err(Error::Internal("the TOTP seed is damaged".to_owned()));
    }
    match outcome {
        Outcome::Disabled => {
            limiter.record_success(&caller.user.username, address);
            let jar = CookieJar::new().add(session::cleared_cookie());
            Ok((jar, StatusCode::NO_CONTENT).into_response())
        }
        Outcome::Rejected => Err(Error::InvalidCredentials),
        Outcome::Conflict => Err(Error::Conflict("the authenticator is not enabled")),
        Outcome::Throttled { retry_after } => Err(Error::TooManyAttempts {
            retry_after: retry_after.whole_seconds().max(1) as u64,
        }),
    }
}

#[cfg(test)]
mod tests;
