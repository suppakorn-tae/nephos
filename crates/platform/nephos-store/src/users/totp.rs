//! Local TOTP two-factor sign-in: persisted password sign-in challenges
//! (AUTH-05, AUTH-06, EP-08, NFR-02). [`begin_password_login`] rechecks
//! the verified password hash and the enabled account under #560's
//! per-user lock, then starts the normal password session (unenrolled) or
//! upserts the single per-user challenge, keyed by the SHA-256 digest of
//! the pending token — only the digest is stored (NFR-02).
//! [`complete_totp_login`] resolves it by that digest, takes the same lock
//! and consumes challenge and factor in the one transaction that replaces
//! the prior session and records the login. [`cancel_totp_login`] deletes
//! exactly one pending digest, repeatably.
//!
//! This crate never imports `nephos-api`, so the factor check stays there:
//! [`complete_totp_login`] takes a caller-supplied verifier callback that
//! judges the submitted factor and rechecks the shared limiter under the
//! lock ([`Attempt`] in, [`Verdict`] out). A wrong factor commits only the
//! failure count (five admitted; `failures` is bounded `0..=5`), then
//! answers are [`CompleteOutcome::Throttled`]. Key errors fail closed;
//! the begin upsert retires any prior challenge.

use sqlx::PgPool;
use thiserror::Error;
use uuid::Uuid;

use crate::secrets::{Error as SecretError, SecretId, SecretStore};

use super::{NewSession, User};

/// The length of every digest here: the SHA-256 of a pending token.
pub const DIGEST_LEN: usize = 32;
/// Failed factor submissions one challenge survives (AUTH-05).
const MAX_FAILURES: i16 = 5;
/// The challenge lifetime in seconds (AUTH-05: TTL 300 seconds).
const CHALLENGE_TTL_SECS: i64 = 300;

#[derive(Debug, Error)]
pub enum Error {
    #[error("database: {0}")]
    Sql(#[from] sqlx::Error),
    #[error("a session token hash must be 32 bytes, got {0}")]
    TokenHashLength(usize),
    /// The encrypted seed could not be read (#588); fails closed.
    #[error("the TOTP seed could not be read: {0}")]
    Seed(#[from] SecretError),
    /// The shared user machinery refused (the per-user lock, #560).
    #[error("users: {0}")]
    Users(#[from] super::Error),
    /// A challenge for a user without an active seed; fails closed.
    #[error("the user behind this challenge has no TOTP seed")]
    NoSeed,
}

pub type Result<T> = std::result::Result<T, Error>;
/// What [`begin_password_login`] decided.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BeginOutcome {
    /// Session started: prior session replaced, last login recorded.
    SessionStarted,
    /// Challenge upserted; no session and no last-login change.
    ChallengeRequired,
    /// The recheck under the lock failed; nothing was written.
    Rejected,
}

/// Phase one of the password sign-in (AUTH-05, EP-08). Under #560's
/// per-user lock it rechecks that `verified_hash` still matches the
/// user's password and that the account is enabled, then branches.
/// **Unenrolled**: the normal password session — #560's guarded insert,
/// session replacement and last-login update, in this transaction,
/// because the branch decision and its effect must share the one lock.
/// **Enrolled**: the single challenge for this user, keyed by
/// `pending_digest` — the SHA-256 of the pending token; only the digest
/// is stored (NFR-02). TTL is 300 seconds, failures start at zero, the
/// upsert retires any prior challenge, `replace` supersedes the prior.
pub async fn begin_password_login(
    pool: &PgPool,
    new: &NewSession<'_>,
    verified_hash: &str,
    pending_digest: &[u8; DIGEST_LEN],
    replace: Option<&[u8]>,
) -> Result<BeginOutcome> {
    if new.token_hash.len() != super::TOKEN_HASH_LEN {
        return Err(Error::TokenHashLength(new.token_hash.len()));
    }
    let mut tx = pool.begin().await?;
    super::tokens::lock_user(&mut tx, new.user_id).await?;
    // Recheck under the lock: a reset or disable that committed while
    // this call waited must not sign in here.
    let enrolled: Option<bool> = sqlx::query_scalar(
        "select u.totp_secret_id is not null from users u join password_credentials pc on pc.user_id = u.id where u.id = $1 and u.disabled_at is null and pc.password_hash = $2",
    )
    .bind(new.user_id)
    .bind(verified_hash)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(enrolled) = enrolled else {
        return Ok(BeginOutcome::Rejected);
    };
    if enrolled {
        // ONE challenge per user: the upsert replaces any prior one, so
        // an old pending token stops working when a new sign-in begins.
        sqlx::query(
            "insert into totp_login_challenges (user_id, token_hash, expires_at, failures) values ($1, $2, clock_timestamp() + make_interval(secs => $3), 0) on conflict (user_id) do update set token_hash = excluded.token_hash, expires_at = excluded.expires_at, failures = 0",
        )
        .bind(new.user_id)
        .bind(pending_digest.as_slice())
        .bind(CHALLENGE_TTL_SECS)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        return Ok(BeginOutcome::ChallengeRequired);
    }
    // Unenrolled: #560's `create_password_session` path — the guarded
    // insert re-verifies hash and enabled account (the lock is held),
    // then the prior session goes and the login is recorded.
    let inserted = sqlx::query(
        "insert into sessions (token_hash, user_id, method, source_ip, user_agent, expires_at) select $1, u.id, 'password', $3::inet, $4, $5 from users u join password_credentials pc on pc.user_id = u.id where u.id = $2 and u.disabled_at is null and pc.password_hash = $6",
    )
    .bind(new.token_hash)
    .bind(new.user_id)
    .bind(new.source_ip.map(|ip| ip.to_string()))
    .bind(new.user_agent)
    .bind(new.expires_at)
    .bind(verified_hash)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if inserted == 0 {
        return Ok(BeginOutcome::Rejected);
    }
    if let Some(previous) = replace {
        sqlx::query("delete from sessions where token_hash = $1")
            .bind(previous)
            .execute(&mut *tx)
            .await?;
    }
    sqlx::query("update users set last_login_at = now(), updated_at = now() where id = $1")
        .bind(new.user_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(BeginOutcome::SessionStarted)
}

/// The second factor a client submits with the pending token.
#[derive(Clone, Copy, Debug)]
pub enum Factor<'a> {
    /// A six-digit TOTP code (RFC 6238).
    Otp(&'a str),
    /// A recovery code (display or bare hex); the verifier turns it into
    /// the stored digest.
    Recovery(&'a str),
}

/// What the store asks the caller's verifier about one submission, under
/// the user lock and before any factor write.
#[derive(Clone, Copy, Debug)]
pub struct Attempt<'a> {
    /// The submitted factor.
    pub factor: Factor<'a>,
    /// The decrypted purpose-`totp` seed; `Some` only for OTP.
    pub seed: Option<&'a [u8]>,
    /// `users.totp_last_used_step`: the last step this account accepted.
    pub saved_step: u64,
}

/// What the caller's verifier decided for one [`Attempt`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// The factor did not match (or is malformed): the store commits one
    /// failure on the challenge and answers [`CompleteOutcome::Invalid`].
    Reject,
    /// A TOTP code accepted at this step; the store persists the step in
    /// the success transaction (RFC 6238 §5.2 replay protection), also
    /// enforcing `step > saved_step` itself.
    OtpStep(u64),
    /// A recovery code accepted; the argument is the SHA-256 digest the
    /// store matches against `totp_recovery_codes` (deletes the row).
    Recovery([u8; DIGEST_LEN]),
    /// The shared limiter says wait: the store persists nothing and
    /// answers [`CompleteOutcome::Throttled`] with this duration.
    Throttled { retry_after: time::Duration },
}

/// What [`complete_totp_login`] decided; storage failures are `Err`.
#[derive(Clone, Debug)]
pub enum CompleteOutcome {
    /// Signed in: challenge and factor consumed, session replaced, last
    /// login recorded — one transaction; carries the committed user.
    SignedIn(User),
    /// The challenge expired or was replaced by a newer sign-in.
    Stale,
    /// The factor does not admit sign-in; one failure was committed.
    Invalid,
    /// Five failures committed; `retry_after` runs until expiry.
    Throttled { retry_after: time::Duration },
}

/// One challenge as reread under the lock.
#[derive(sqlx::FromRow)]
struct ChallengeRow {
    failures: i16,
    expired: bool,
    retry_secs: f64,
}

/// The factor a committed success consumed, for the session insert.
enum Consumed {
    Otp { step: u64 },
    Recovery,
}

/// Phase two of the password sign-in (AUTH-05, AUTH-06). Resolves the
/// challenge by the SHA-256 digest of the pending token, takes #560's
/// per-user lock, rechecks the enabled state and rereads the challenge by
/// the same digest — so expiry is evaluated after the lock, and a
/// challenge replaced (or expired) while this call waited is
/// [`CompleteOutcome::Stale`]. Under the lock, before any factor write,
/// the caller's verifier gets the [`Attempt`]: it rechecks the shared
/// limiter and judges the factor with the API primitives, and may answer
/// [`Verdict::Throttled`], persisting nothing. A wrong factor commits
/// only the failure count; at five committed failures further answers
/// are [`CompleteOutcome::Throttled`]. On success — an OTP step strictly
/// greater than `totp_last_used_step` (persisted with the session;
/// `sessions.totp_verified_at` is set for OTP completions only), or a
/// matching `totp_recovery_codes` row (deleted) — the challenge is
/// consumed, the prior session replaced, the new session inserted and the
/// last login recorded, all in one transaction.
pub async fn complete_totp_login<V>(
    pool: &PgPool,
    secrets: &SecretStore,
    new: &NewSession<'_>,
    pending_digest: &[u8; DIGEST_LEN],
    factor: Factor<'_>,
    replace: Option<&[u8]>,
    verifier: V,
) -> Result<CompleteOutcome>
where
    V: Fn(&Attempt<'_>) -> Verdict,
{
    if new.token_hash.len() != super::TOKEN_HASH_LEN {
        return Err(Error::TokenHashLength(new.token_hash.len()));
    }
    // Resolve the user by the pending digest, without the lock: a miss
    // means replaced or never-existed — stale either way, and the lock
    // would only serialise the same answer.
    let user_id: Option<Uuid> =
        sqlx::query_scalar("select user_id from totp_login_challenges where token_hash = $1")
            .bind(pending_digest.as_slice())
            .fetch_optional(pool)
            .await?;
    let Some(user_id) = user_id else {
        return Ok(CompleteOutcome::Stale);
    };
    let mut tx = pool.begin().await?;
    super::tokens::lock_user(&mut tx, user_id).await?;
    // Recheck the enabled state under the lock: an account disabled
    // while this call waited must not complete.
    let disabled: bool =
        sqlx::query_scalar("select disabled_at is not null from users where id = $1")
            .bind(user_id)
            .fetch_one(&mut *tx)
            .await?;
    if disabled {
        return Ok(CompleteOutcome::Invalid);
    }
    // Reread by the same digest: expiry is evaluated here after the lock
    // (clock_timestamp — now() is frozen at tx start); gone means replaced.
    let challenge: Option<ChallengeRow> = sqlx::query_as(
        "select c.failures, c.expires_at <= clock_timestamp() as expired, greatest(extract(epoch from (c.expires_at - clock_timestamp())), 0)::float8 as retry_secs from totp_login_challenges c where c.user_id = $1 and c.token_hash = $2",
    )
    .bind(user_id)
    .bind(pending_digest.as_slice())
    .fetch_optional(&mut *tx)
    .await?;
    let Some(challenge) = challenge else {
        return Ok(CompleteOutcome::Stale);
    };
    if challenge.expired {
        return Ok(CompleteOutcome::Stale);
    }
    if challenge.failures >= MAX_FAILURES {
        return Ok(CompleteOutcome::Throttled {
            retry_after: time::Duration::seconds(challenge.retry_secs.max(0.0) as i64),
        });
    }
    // Under the lock, before any factor write: the verifier rechecks the
    // shared limiter and judges the factor. A missing or undecryptable
    // seed fails closed before the callback runs.
    let (secret_id, last_step): (Option<Uuid>, Option<i64>) =
        sqlx::query_as("select totp_secret_id, totp_last_used_step from users where id = $1")
            .bind(user_id)
            .fetch_one(&mut *tx)
            .await?;
    let saved_step = last_step.unwrap_or(0).max(0) as u64;
    let seed_row = match factor {
        Factor::Otp(_) => {
            let Some(secret_id) = secret_id else {
                return Err(Error::NoSeed);
            };
            let id = SecretId::from_uuid(secret_id);
            Some(secrets.get_in_tx(&mut tx, id).await?)
        }
        Factor::Recovery(_) => None,
    };
    let seed = seed_row.as_ref().map(|plaintext| plaintext.expose());
    let attempt = Attempt {
        factor,
        seed,
        saved_step,
    };
    let consumed = match verifier(&attempt) {
        Verdict::Throttled { retry_after } => {
            return Ok(CompleteOutcome::Throttled { retry_after });
        }
        Verdict::Reject => None,
        // The store enforces the replay rule itself: only a step strictly
        // greater than the saved one counts.
        Verdict::OtpStep(step) if step > saved_step => Some(Consumed::Otp { step }),
        Verdict::OtpStep(_) => None,
        Verdict::Recovery(digest) => {
            let deleted = sqlx::query(
                "delete from totp_recovery_codes where user_id = $1 and code_hash = $2",
            )
            .bind(user_id)
            .bind(digest)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            (deleted > 0).then_some(Consumed::Recovery)
        }
    };
    let Some(consumed) = consumed else {
        // A wrong factor commits only the failure count: the challenge
        // survives with one more failure (the lock is held, so no other
        // writer moves the row between read and update).
        sqlx::query("update totp_login_challenges set failures = failures + 1 where user_id = $1 and token_hash = $2")
        .bind(user_id)
        .bind(pending_digest.as_slice())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        return Ok(CompleteOutcome::Invalid);
    };
    // One transaction: consume challenge and factor, replace the prior
    // session, insert the new one and record the login.
    sqlx::query("delete from totp_login_challenges where user_id = $1 and token_hash = $2")
        .bind(user_id)
        .bind(pending_digest.as_slice())
        .execute(&mut *tx)
        .await?;
    if let Consumed::Otp { step } = consumed {
        sqlx::query("update users set totp_last_used_step = $2 where id = $1")
            .bind(user_id)
            .bind(step as i64)
            .execute(&mut *tx)
            .await?;
    }
    let otp = matches!(consumed, Consumed::Otp { .. });
    sqlx::query(
        "insert into sessions (token_hash, user_id, method, source_ip, user_agent, expires_at, totp_verified_at) values ($1, $2, 'password', $3::inet, $4, $5, case when $6 then now() else null end)",
    )
    .bind(new.token_hash)
    .bind(user_id)
    .bind(new.source_ip.map(|ip| ip.to_string()))
    .bind(new.user_agent)
    .bind(new.expires_at)
    .bind(otp)
    .execute(&mut *tx)
    .await?;
    if let Some(previous) = replace {
        sqlx::query("delete from sessions where token_hash = $1")
            .bind(previous)
            .execute(&mut *tx)
            .await?;
    }
    // The last-login update and the committed user in one statement.
    let user: User = sqlx::query_as::<_, User>(concat!(
        "update users u set last_login_at = now(), updated_at = now() \
         where u.id = $1 returning ",
        user_fields!(),
    ))
    .bind(user_id)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(CompleteOutcome::SignedIn(user))
}

/// Deletes exactly the challenge for `pending_digest` (#589's inverse);
/// an absent digest is a success, so a retried or double cancel repeats.
pub async fn cancel_totp_login(pool: &PgPool, pending_digest: &[u8; DIGEST_LEN]) -> Result<()> {
    sqlx::query("delete from totp_login_challenges where token_hash = $1")
        .bind(pending_digest.as_slice())
        .execute(pool)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests;
