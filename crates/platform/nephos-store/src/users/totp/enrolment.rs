//! Session-bound TOTP enrolment persistence (#591; AUTH-05, AUTH-06,
//! NFR-02). [`totp_status`] reads the account's flags — a local password
//! (`available`), an active seed (`enabled`) — with no session requirement,
//! so a linked OIDC browser reads its own status. [`begin_totp_enrolment`]
//! rechecks the live password session, the current password hash and the
//! unenrolled account under #560's lock, then persists the fresh encrypted
//! seed (purpose `totp`) bound to the initiating session hash for ten
//! minutes; starting again REPLACES the enrolment and deletes the old
//! pending seed (#589's enrolment-row-first ordering).
//! [`confirm_totp_enrolment`] promotes that seed in the one transaction
//! that links it, saves the step, persists the ten recovery digests,
//! rotates the verified password session, ends the other credentials
//! (#589's `end_credentials`) and writes the audit row — the enrolment row
//! is unlinked BEFORE the credential cleanup, so the promoted row is out
//! of its reach. The factor check stays in `nephos-api`: the locked
//! verifier-callback pattern of [`super::complete_totp_login`] ([`Attempt`]
//! in, [`Verdict`] out); a wrong code commits only the failure count, five
//! admitted, then the interval answers [`ConfirmEnrolmentOutcome::Throttled`].
//! Key errors fail closed; no credential material reaches a log or audit.

use sqlx::PgPool;
use thiserror::Error;
use uuid::Uuid;

use crate::audit::{self, ActorKind, NewAuditEntry, Outcome};
use crate::secrets::{SecretId, SecretStore};
use crate::users::tokens::{end_credentials, lock_user};
use crate::users::{NewSession, TOKEN_HASH_LEN, User};

use super::{Attempt, DIGEST_LEN, Factor, Verdict};

/// The length of a fresh TOTP seed: 160 bits (RFC 4226 / RFC 6238).
const SEED_LEN: usize = 20;
/// Failed codes one enrolment survives (AUTH-05).
const MAX_FAILURES: i16 = 5;
/// The enrolment window in seconds: ten minutes (AUTH-05).
const ENROLMENT_TTL_SECS: i64 = 600;
/// The recovery digests a confirmation persists.
const RECOVERY_COUNT: usize = 10;

/// Why an enrolment operation did not happen.
#[derive(Debug, Error)]
pub enum Error {
    /// The database refused the query.
    #[error("database: {0}")]
    Sql(#[from] sqlx::Error),
    /// The shared user machinery refused (the per-user lock, #560).
    #[error("users: {0}")]
    Users(#[from] crate::users::Error),
    /// The encrypted seed could not be read; fails closed.
    #[error("the TOTP seed could not be read: {0}")]
    Seed(#[from] crate::secrets::Error),
    /// The audit append failed; the promotion rolls back with it.
    #[error("audit: {0}")]
    Audit(#[from] crate::Error),
    /// A session token hash must be exactly [`TOKEN_HASH_LEN`] bytes.
    #[error("a session token hash must be {TOKEN_HASH_LEN} bytes, got {0}")]
    SessionHashLength(usize),
    /// A fresh seed is exactly [`SEED_LEN`] bytes.
    #[error("a TOTP seed must be {SEED_LEN} bytes, got {0}")]
    SeedLength(usize),
    /// A confirmation carries exactly [`RECOVERY_COUNT`] recovery digests.
    #[error("a confirmation carries exactly {RECOVERY_COUNT} recovery codes, got {0}")]
    RecoveryCount(usize),
}

/// `Result` with the enrolment error attached.
pub type Result<T> = std::result::Result<T, Error>;

/// What [`totp_status`] answers (AUTH-05): two flags, no seed material.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TotpStatus {
    /// A local password exists (the account can enrol).
    pub available: bool,
    /// An active encrypted seed is linked (`users.totp_secret_id`).
    pub enabled: bool,
}

/// The TOTP status of one account. No session is required, so a linked
/// OIDC browser reads its own status; a missing user answers both `false`.
pub async fn totp_status(pool: &PgPool, user_id: Uuid) -> Result<TotpStatus> {
    let (available, enabled): (bool, bool) = sqlx::query_as(
        "select exists (select 1 from password_credentials pc where pc.user_id = $1), \
                (select u.totp_secret_id is not null from users u where u.id = $1)",
    )
    .bind(user_id)
    .fetch_one(pool)
    .await?;
    Ok(TotpStatus { available, enabled })
}

/// What [`begin_totp_enrolment`] decided.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BeginEnrolmentOutcome {
    /// Persisted, bound to the initiating session for ten minutes; a
    /// replaced pending seed was deleted with it.
    Started,
    /// The recheck under the lock failed (no live session, stale hash,
    /// disabled/must-change account, already enrolled); nothing written.
    Rejected,
}

/// Starts the pending enrolment (AUTH-05). Under #560's lock it rechecks
/// that `session_hash` is a LIVE local-password session of `user_id`, that
/// `verified_hash` matches the current password, and that the account is
/// not disabled, `must_change` or already enrolled — anything else is
/// [`BeginEnrolmentOutcome::Rejected`]. The fresh 20-byte seed is
/// encrypted (purpose `totp`, `put_in_tx`) and bound to the session hash
/// for ten minutes; starting again REPLACES the enrolment and deletes the
/// old seed — enrolment row FIRST (#589's ordering: the restrict FK).
pub async fn begin_totp_enrolment(
    pool: &PgPool,
    user_id: Uuid,
    session_hash: &[u8],
    verified_hash: &str,
    secrets: &SecretStore,
    seed: &[u8],
) -> Result<BeginEnrolmentOutcome> {
    if session_hash.len() != TOKEN_HASH_LEN {
        return Err(Error::SessionHashLength(session_hash.len()));
    }
    if seed.len() != SEED_LEN {
        return Err(Error::SeedLength(seed.len()));
    }
    let mut tx = pool.begin().await?;
    lock_user(&mut tx, user_id).await?;
    // Recheck under the lock: a concurrent change must not start here.
    let eligible: bool = sqlx::query_scalar(
        "select exists (
            select 1 from users u
            join password_credentials pc on pc.user_id = u.id
            where u.id = $1
              and u.disabled_at is null
              and pc.password_hash = $2
              and not pc.must_change
              and u.totp_secret_id is null
              and exists (
                  select 1 from sessions s
                  where s.user_id = u.id
                    and s.token_hash = $3
                    and s.method = 'password'
                    and s.expires_at > clock_timestamp()
              )
        )",
    )
    .bind(user_id)
    .bind(verified_hash)
    .bind(session_hash)
    .fetch_one(&mut *tx)
    .await?;
    if !eligible {
        return Ok(BeginEnrolmentOutcome::Rejected);
    }
    let secret_id = secrets.put_in_tx(&mut tx, "totp", seed).await?;
    // REPLACE: the old enrolment row goes first (on delete restrict), then
    // the seed it referenced — #589's invalidate_pending_totp ordering.
    let old_seed: Option<Uuid> =
        sqlx::query_scalar("delete from totp_enrolments where user_id = $1 returning secret_id")
            .bind(user_id)
            .fetch_optional(&mut *tx)
            .await?;
    if let Some(old) = old_seed {
        sqlx::query("delete from secrets where id = $1")
            .bind(old)
            .execute(&mut *tx)
            .await?;
    }
    sqlx::query(
        "insert into totp_enrolments (user_id, session_hash, secret_id, expires_at, failures) \
         values ($1, $2, $3, clock_timestamp() + make_interval(secs => $4), 0)",
    )
    .bind(user_id)
    .bind(session_hash)
    .bind(secret_id.as_uuid())
    .bind(ENROLMENT_TTL_SECS)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(BeginEnrolmentOutcome::Started)
}

/// What [`confirm_totp_enrolment`] decided; storage failures are `Err`.
/// No seed material: the promoted state is flags and ids only.
#[derive(Clone, Debug)]
pub enum ConfirmEnrolmentOutcome {
    /// Promoted in one transaction (the SAME seed row linked, step saved,
    /// digests persisted, session rotated, credentials ended, audit
    /// written); carries the committed user.
    Enrolled(User),
    /// No enrolment, one bound to a different session, or expired.
    Stale,
    /// The account already has an active seed (`users.totp_secret_id`).
    AlreadyEnabled,
    /// The code did not match: one failure committed on the enrolment.
    Invalid,
    /// Five failures committed; further attempts are throttled with the
    /// remaining interval until expiry (HTTP 429).
    Throttled { retry_after: time::Duration },
}

/// One enrolment as reread under the lock.
#[derive(sqlx::FromRow)]
struct EnrolmentRow {
    secret_id: Uuid,
    session_hash: Vec<u8>,
    failures: i16,
    expired: bool,
    retry_secs: f64,
    enabled: bool,
    session_live: bool,
}

/// Confirms the pending enrolment (AUTH-05, AUTH-06). Requires the SAME
/// live local-password session that began it and a valid code within ten
/// minutes. Under #560's lock it rechecks account, session/method, binding,
/// expiry and (through the verifier) the shared limiter, then runs the
/// verifier callback of [`super::complete_totp_login`]: a wrong code
/// commits ONLY the failure count; at five failures further attempts answer
/// [`ConfirmEnrolmentOutcome::Throttled`] with the remaining interval. On
/// success the SAME encrypted row is promoted — link, never copy — the
/// step saved to `totp_last_used_step`, the ten digests persisted, the
/// verified session inserted, the other credentials ended and the audit
/// row written, all in one transaction. The enrolment row is deleted
/// BEFORE `end_credentials`, whose cleanup cannot reach the promoted row.
#[allow(clippy::too_many_arguments)] // the four parameter groups of #591
pub async fn confirm_totp_enrolment<V>(
    pool: &PgPool,
    secrets: &SecretStore,
    user_id: Uuid,
    session_hash: &[u8],
    new: &NewSession<'_>,
    recovery_digests: &[[u8; DIGEST_LEN]],
    factor: Factor<'_>,
    verifier: V,
) -> Result<ConfirmEnrolmentOutcome>
where
    V: Fn(&Attempt<'_>) -> Verdict,
{
    if session_hash.len() != TOKEN_HASH_LEN {
        return Err(Error::SessionHashLength(session_hash.len()));
    }
    if new.token_hash.len() != TOKEN_HASH_LEN {
        return Err(Error::SessionHashLength(new.token_hash.len()));
    }
    if recovery_digests.len() != RECOVERY_COUNT {
        return Err(Error::RecoveryCount(recovery_digests.len()));
    }
    let mut tx = pool.begin().await?;
    lock_user(&mut tx, user_id).await?;
    // Reread under the lock (clock_timestamp — now() is frozen at tx
    // start), so a change committed while this call waited shows here.
    let enrolment: Option<EnrolmentRow> = sqlx::query_as(
        "select e.secret_id, e.session_hash, e.failures, \
                e.expires_at <= clock_timestamp() as expired, \
                greatest(extract(epoch from (e.expires_at - clock_timestamp())), 0)::float8 \
                    as retry_secs, \
                u.totp_secret_id is not null as enabled, \
                exists (
                    select 1 from sessions s
                    where s.user_id = u.id and s.token_hash = $2 \
                      and s.method = 'password' and u.disabled_at is null \
                      and s.expires_at > clock_timestamp()
                ) as session_live \
         from totp_enrolments e join users u on u.id = e.user_id \
         where e.user_id = $1",
    )
    .bind(user_id)
    .bind(session_hash)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(enrolment) = enrolment else {
        return Ok(ConfirmEnrolmentOutcome::Stale);
    };
    if enrolment.session_hash != session_hash {
        return Ok(ConfirmEnrolmentOutcome::Stale);
    }
    if enrolment.enabled {
        return Ok(ConfirmEnrolmentOutcome::AlreadyEnabled);
    }
    if !enrolment.session_live {
        return Ok(ConfirmEnrolmentOutcome::Stale);
    }
    if enrolment.expired {
        return Ok(ConfirmEnrolmentOutcome::Stale);
    }
    if enrolment.failures >= MAX_FAILURES {
        return Ok(ConfirmEnrolmentOutcome::Throttled {
            retry_after: time::Duration::seconds(enrolment.retry_secs.max(0.0) as i64),
        });
    }
    // The pending seed: a missing row or an undecryptable ciphertext fails
    // closed before the callback runs.
    let plaintext = secrets
        .get_in_tx(&mut tx, SecretId::from_uuid(enrolment.secret_id))
        .await?;
    // Judged against step 0: before promotion `totp_last_used_step` is
    // NULL (0017's null-pair check); the accepted step becomes the saved one.
    let attempt = Attempt {
        factor,
        seed: Some(plaintext.expose()),
        saved_step: 0,
    };
    let step = match verifier(&attempt) {
        Verdict::Throttled { retry_after } => {
            return Ok(ConfirmEnrolmentOutcome::Throttled { retry_after });
        }
        // The store enforces the replay rule itself: only a step strictly
        // greater than the saved one counts.
        Verdict::OtpStep(step) if step > 0 => Some(step),
        Verdict::OtpStep(_) => None,
        // Recovery codes do not exist before promotion; fail closed.
        Verdict::Recovery(_) => None,
        Verdict::Reject => None,
    };
    let Some(step) = step else {
        // A wrong code commits only the failure count (the lock is held).
        sqlx::query("update totp_enrolments set failures = failures + 1 where user_id = $1")
            .bind(user_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        return Ok(ConfirmEnrolmentOutcome::Invalid);
    };
    // One transaction, in the one order the foreign keys allow:
    // 1. UNLINK the enrolment row FIRST: #589's invalidate_pending_totp
    //    (inside end_credentials) reaches a pending seed only through the
    //    enrolment's `returning secret_id`, which is now empty.
    sqlx::query("delete from totp_enrolments where user_id = $1")
        .bind(user_id)
        .execute(&mut *tx)
        .await?;
    // 2. PROMOTE the SAME encrypted row: link it (never copy) and save the
    //    confirmation step (RFC 6238 replay protection).
    sqlx::query(
        "update users set totp_secret_id = $2, totp_last_used_step = $3, updated_at = now() \
         where id = $1",
    )
    .bind(user_id)
    .bind(enrolment.secret_id)
    .bind(step as i64)
    .execute(&mut *tx)
    .await?;
    // 3. The ten recovery digests (SHA-256 of the codes, never the codes).
    for digest in recovery_digests {
        sqlx::query("insert into totp_recovery_codes (user_id, code_hash) values ($1, $2)")
            .bind(user_id)
            .bind(digest)
            .execute(&mut *tx)
            .await?;
    }
    // 4. The verified password session: the enrolment's session rotates
    //    into this one, stamped totp_verified_at (0017: password method).
    sqlx::query(
        "insert into sessions (token_hash, user_id, method, source_ip, user_agent, expires_at, \
         totp_verified_at) values ($1, $2, 'password', $3::inet, $4, $5, now())",
    )
    .bind(new.token_hash)
    .bind(user_id)
    .bind(new.source_ip.map(|ip| ip.to_string()))
    .bind(new.user_agent)
    .bind(new.expires_at)
    .execute(&mut *tx)
    .await?;
    // 5. End the OTHER sessions + revoke tokens (#589's end_credentials,
    //    `keep` spares the new session): the enrolment is unlinked and
    //    the seed sits behind users.totp_secret_id — out of its reach.
    end_credentials(&mut tx, user_id, Some(new.token_hash)).await?;
    // 6. The audit row, in this transaction: actor and target IDs only —
    //    no credential material (NFR-02).
    let user: User = sqlx::query_as::<_, User>(concat!(
        "select ",
        user_fields!(),
        " from users u where u.id = $1",
    ))
    .bind(user_id)
    .fetch_one(&mut *tx)
    .await?;
    audit::record(
        &mut *tx,
        &NewAuditEntry {
            actor_kind: ActorKind::User,
            actor_id: Some(user.id),
            actor_name: user.username.clone(),
            project_id: None,
            action: "auth.totp.enrol".to_owned(),
            target_kind: Some("user".to_owned()),
            target_id: Some(user.id),
            operation_id: None,
            outcome: Outcome::Ok,
            source_ip: new.source_ip,
            detail: None,
        },
    )
    .await?;
    tx.commit().await?;
    Ok(ConfirmEnrolmentOutcome::Enrolled(user))
}

#[cfg(test)]
mod tests;
