//! Transactional removal of the local TOTP factor (#592): self-disable
//! ([`disable_totp`]) and administrator reset of another local account
//! ([`reset_totp`]). Each clears the active and pending seed links and
//! their encrypted rows, replay step, recovery codes and challenges,
//! revokes every session and token and audits — in ONE transaction —
//! composing #560's `end_credentials` (with #589's invalidation).

use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

use crate::audit::{ActorKind, NewAuditEntry, Outcome};
use crate::secrets::{SecretId, SecretStore};
use crate::users::TOKEN_HASH_LEN;
use crate::users::tokens::end_credentials;

use super::{Attempt, Error, Factor, Result, Verdict};

// The two sign-in types below are a PURE MOVE out of `users::totp` (400-line cap).
/// One challenge as reread under the lock.
#[derive(sqlx::FromRow)]
pub(super) struct ChallengeRow {
    pub(super) failures: i16,
    pub(super) expired: bool,
    pub(super) retry_secs: f64,
}

/// The factor a committed success consumed, for the session insert.
pub(super) enum Consumed {
    Otp { step: u64 },
    Recovery,
}

/// What [`disable_totp`] decided; storage failures are `Err`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DisableOutcome {
    /// The factor and all its state removed, sessions and tokens revoked, audited.
    Disabled,
    /// The recheck under the lock failed or the factor was not a fresh OTP
    /// code: nothing was written.
    Rejected,
    /// The user is already off: there is no active factor to remove.
    Conflict,
    /// The caller's limiter check said wait: nothing was written.
    Throttled { retry_after: time::Duration },
}

/// What [`reset_totp`] decided; storage failures are `Err`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResetOutcome {
    /// The target's factor and pending enrolment cleared, every target
    /// session and token revoked and the audit written — one transaction.
    Reset,
    /// Already off with no enrolment: a NO-OP — nothing changed, no
    /// revocation, no second audit (a repeat reset audits exactly once).
    NoOp,
    /// No user has the target id.
    Missing,
    /// The target is an OIDC-only account: no local factor to reset (AUTH-01).
    Conflict,
    /// The actor may not reset: self-reset, or a missing, disabled, demoted
    /// (admin revoked) actor or a session that is not live.
    Forbidden,
}

/// The user row [`disable_totp`] rechecks under the lock.
#[derive(sqlx::FromRow)]
struct DisableState {
    username: String,
    totp_secret_id: Option<Uuid>,
    totp_last_used_step: Option<i64>,
    hash_ok: bool,
    session_live: bool,
}

/// The target row [`reset_totp`] reads under its lock.
#[derive(sqlx::FromRow)]
struct TargetState {
    totp_secret_id: Option<Uuid>,
    /// The target has a local password: a local account (AUTH-01).
    has_password: bool,
    pending: bool,
    recovery: bool,
    challenge: bool,
}

/// #560's per-user lock (`users::tokens::lock_user`'s statement), missing
/// row tolerated: `false` answers a typed outcome. Same lock, same guarantees.
async fn lock_user_or_missing(tx: &mut Transaction<'_, Postgres>, user_id: Uuid) -> Result<bool> {
    let locked: Option<Uuid> =
        sqlx::query_scalar("select id from users where id = $1 for no key update")
            .bind(user_id)
            .fetch_optional(&mut **tx)
            .await?;
    Ok(locked.is_some())
}

/// Writes one audit row in the caller's transaction via the executor-aware
/// [`crate::audit::record`] (NFR-04). A database failure carries to [`Error::Sql`].
async fn record_in_tx(tx: &mut Transaction<'_, Postgres>, entry: &NewAuditEntry) -> Result<()> {
    crate::audit::record(&mut **tx, entry)
        .await
        .map_err(|e| match e {
            crate::Error::Sql(sql) => Error::Sql(sql),
            other => Error::Sql(sqlx::Error::Protocol(other.to_string())),
        })?;
    Ok(())
}

/// Deletes the pending enrolment row, then its seed — row first because
/// `totp_enrolments.secret_id` is `on delete restrict` (0017), as #589
/// orders them. Returns the removed pending seed id, if any.
async fn remove_pending(tx: &mut Transaction<'_, Postgres>, user_id: Uuid) -> Result<Option<Uuid>> {
    let pending_seed: Option<Uuid> =
        sqlx::query_scalar("delete from totp_enrolments where user_id = $1 returning secret_id")
            .bind(user_id)
            .fetch_optional(&mut **tx)
            .await?;
    if let Some(seed) = pending_seed {
        sqlx::query("delete from secrets where id = $1")
            .bind(seed)
            .execute(&mut **tx)
            .await?;
    }
    Ok(pending_seed)
}

/// Unlinks the active seed from `users` (both factor columns null in one
/// write — 0017's null-pair check), BEFORE deleting its row: the restrict
/// FK never blocks, the row is never orphaned. A seed already removed as
/// the pending one is not deleted twice.
async fn remove_active(
    tx: &mut Transaction<'_, Postgres>,
    user_id: Uuid,
    active_seed: Uuid,
    pending_seed: Option<Uuid>,
) -> Result<()> {
    sqlx::query(
        "update users set totp_secret_id = null, totp_last_used_step = null, updated_at = now() \
         where id = $1",
    )
    .bind(user_id)
    .execute(&mut **tx)
    .await?;
    if Some(active_seed) != pending_seed {
        sqlx::query("delete from secrets where id = $1")
            .bind(active_seed)
            .execute(&mut **tx)
            .await?;
    }
    Ok(())
}

/// Clears the replay state and challenges; `end_credentials` runs after.
async fn clear_state(tx: &mut Transaction<'_, Postgres>, user_id: Uuid) -> Result<()> {
    sqlx::query("delete from totp_recovery_codes where user_id = $1")
        .bind(user_id)
        .execute(&mut **tx)
        .await?;
    sqlx::query("delete from totp_login_challenges where user_id = $1")
        .bind(user_id)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Self-disable (AUTH-04..06, NFR-02): a LIVE local-password session, the
/// CURRENT password hash and a FRESH authenticator code — recovery codes
/// are for sign-in ONLY, never accepted here. Under #560's per-user lock
/// it rechecks the verified hash, active factor, enabled account and live
/// session; the caller's verifier (the #590 [`Attempt`]/[`Verdict`]
/// callback) rechecks the shared limiter and judges the factor, and the
/// store enforces FRESHNESS itself: only a step strictly greater than
/// `totp_last_used_step` counts, a replay (step ≤ saved) is
/// [`DisableOutcome::Rejected`]; already off is [`DisableOutcome::Conflict`].
/// Success removes all factor state in ONE transaction (pending enrolment
/// first, the active seed unlinked from `users` before its row is deleted),
/// revokes via #560's `end_credentials` and audits `auth.totp.disable` —
/// actor and target ids, NO credential material.
pub async fn disable_totp<V>(
    pool: &PgPool,
    secrets: &SecretStore,
    user_id: Uuid,
    session_hash: &[u8],
    verified_hash: &str,
    factor: Factor<'_>,
    verifier: V,
) -> Result<DisableOutcome>
where
    V: Fn(&Attempt<'_>) -> Verdict,
{
    if session_hash.len() != TOKEN_HASH_LEN {
        return Err(Error::TokenHashLength(session_hash.len()));
    }
    let mut tx = pool.begin().await?;
    if !lock_user_or_missing(&mut tx, user_id).await? {
        return Ok(DisableOutcome::Rejected);
    }
    // Recheck under the lock: hash, enabled account and live session must
    // still hold; an absent active factor is the CONFLICT, not an error.
    let state: Option<DisableState> = sqlx::query_as(
        "select u.username, u.totp_secret_id, u.totp_last_used_step, \
                exists (select 1 from password_credentials pc \
                        where pc.user_id = u.id and pc.password_hash = $2) as hash_ok, \
                exists (select 1 from sessions s \
                        where s.user_id = u.id and s.token_hash = $3 \
                          and s.method = 'password' \
                          and s.expires_at > statement_timestamp()) as session_live \
         from users u \
         where u.id = $1 and u.disabled_at is null",
    )
    .bind(user_id)
    .bind(verified_hash)
    .bind(session_hash)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(state) = state.filter(|s| s.hash_ok && s.session_live) else {
        return Ok(DisableOutcome::Rejected);
    };
    let Some(active_seed) = state.totp_secret_id else {
        return Ok(DisableOutcome::Conflict);
    };
    // Recovery codes are for sign-in only: never accepted here.
    if matches!(factor, Factor::Recovery(_)) {
        return Ok(DisableOutcome::Rejected);
    }
    // The seed goes to the verifier via the [`Attempt`]; a missing or
    // undecryptable seed fails closed before the callback (#590's pattern).
    let saved_step = state.totp_last_used_step.unwrap_or(0).max(0) as u64;
    let plaintext = secrets
        .get_in_tx(&mut tx, SecretId::from_uuid(active_seed))
        .await?;
    let attempt = Attempt {
        factor,
        seed: Some(plaintext.expose()),
        saved_step,
    };
    match verifier(&attempt) {
        Verdict::Reject | Verdict::Recovery(_) => return Ok(DisableOutcome::Rejected),
        Verdict::Throttled { retry_after } => {
            return Ok(DisableOutcome::Throttled { retry_after });
        }
        // FRESHNESS, store-enforced: a step at or below the saved one replays.
        Verdict::OtpStep(step) if step > saved_step => {}
        Verdict::OtpStep(_) => return Ok(DisableOutcome::Rejected),
    }
    // ONE transaction: pending enrolment row then its seed (restrict FK),
    // the active seed unlinked from `users` before its row is deleted, the
    // replay/recovery state and challenges, #560's revocation of ALL
    // sessions and tokens, then the audit row — one lock, one commit.
    let pending_seed = remove_pending(&mut tx, user_id).await?;
    remove_active(&mut tx, user_id, active_seed, pending_seed).await?;
    clear_state(&mut tx, user_id).await?;
    end_credentials(&mut tx, user_id, None).await?;
    record_in_tx(
        &mut tx,
        &NewAuditEntry {
            actor_kind: ActorKind::User,
            actor_id: Some(user_id),
            actor_name: state.username,
            project_id: None,
            action: "auth.totp.disable".to_owned(),
            target_kind: Some("user".to_owned()),
            target_id: Some(user_id),
            operation_id: None,
            outcome: Outcome::Ok,
            source_ip: None,
            // No credential material: ids and action only (NFR-02).
            detail: None,
        },
    )
    .await?;
    tx.commit().await?;
    Ok(DisableOutcome::Disabled)
}

/// Administrator reset (AUTH-04, ACC-02): an actor with a LIVE ADMIN
/// browser session removes another local account's factor. The target must
/// be a DIFFERENT local account: self-reset [`ResetOutcome::Forbidden`],
/// unknown target [`ResetOutcome::Missing`], OIDC-only target
/// [`ResetOutcome::Conflict`]. The actor/target row locks are taken in
/// UUID ORDER — lower id first, #560's lock statement — so concurrent
/// resets of the same pair in opposite directions queue on the same first
/// lock and cannot deadlock. The actor's live session AND admin status
/// are rechecked under those locks, when WRITING: a disable, demotion or
/// session end committed while this call queued answers
/// [`ResetOutcome::Forbidden`]. When state changed, the target's factor
/// and pending enrolment clear and ALL its sessions and tokens revoke in
/// the mutation transaction; already-off with no enrolment is a
/// [`ResetOutcome::NoOp`]: no revocation, no second audit. Password reset
/// alone keeps the factor (#589); sole-admin loss is a break-glass follow-up.
pub async fn reset_totp(
    pool: &PgPool,
    actor_id: Uuid,
    actor_session_hash: &[u8],
    target_id: Uuid,
) -> Result<ResetOutcome> {
    if actor_session_hash.len() != TOKEN_HASH_LEN {
        return Err(Error::TokenHashLength(actor_session_hash.len()));
    }
    // A self-reset is forbidden before anything else: it would lock one
    // row twice and audit an actor against itself.
    if actor_id == target_id {
        return Ok(ResetOutcome::Forbidden);
    }
    let mut tx = pool.begin().await?;
    // UUID-ORDERED actor/target locks: the lower id first.
    let (first, second) = (actor_id.min(target_id), actor_id.max(target_id));
    for id in [first, second] {
        if !lock_user_or_missing(&mut tx, id).await? {
            return Ok(if id == actor_id {
                ResetOutcome::Forbidden
            } else {
                ResetOutcome::Missing
            });
        }
    }
    // Recheck the actor WHEN WRITING, under both locks.
    let actor_name: Option<String> = sqlx::query_scalar(
        "select u.username from users u \
         where u.id = $1 and u.disabled_at is null and u.is_admin \
           and exists (select 1 from sessions s \
                       where s.user_id = u.id and s.token_hash = $2 \
                         and s.expires_at > statement_timestamp())",
    )
    .bind(actor_id)
    .bind(actor_session_hash)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(actor_name) = actor_name else {
        return Ok(ResetOutcome::Forbidden);
    };
    // The target, under its lock: missing, OIDC-only, or state to clear.
    let target: Option<TargetState> = sqlx::query_as(
        "select u.totp_secret_id, \
                exists (select 1 from password_credentials pc \
                        where pc.user_id = u.id) as has_password, \
                exists (select 1 from totp_enrolments e \
                        where e.user_id = u.id) as pending, \
                exists (select 1 from totp_recovery_codes r \
                        where r.user_id = u.id) as recovery, \
                exists (select 1 from totp_login_challenges c \
                        where c.user_id = u.id) as challenge \
         from users u where u.id = $1",
    )
    .bind(target_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(target) = target else {
        return Ok(ResetOutcome::Missing);
    };
    if !target.has_password {
        return Ok(ResetOutcome::Conflict);
    }
    let changed =
        target.totp_secret_id.is_some() || target.pending || target.recovery || target.challenge;
    if !changed {
        // Already off with no enrolment: a NO-OP — no revocation, no
        // second audit.
        return Ok(ResetOutcome::NoOp);
    }
    // ONE transaction, the self-disable's order: pending first, then the
    // active seed (unlinked before its row is deleted), replay/recovery
    // state and challenges, #560's revocation of ALL target sessions and
    // tokens — only because state changed — then the audit row.
    let pending_seed = remove_pending(&mut tx, target_id).await?;
    if let Some(active_seed) = target.totp_secret_id {
        remove_active(&mut tx, target_id, active_seed, pending_seed).await?;
    }
    clear_state(&mut tx, target_id).await?;
    end_credentials(&mut tx, target_id, None).await?;
    record_in_tx(
        &mut tx,
        &NewAuditEntry {
            actor_kind: ActorKind::User,
            actor_id: Some(actor_id),
            actor_name,
            project_id: None,
            action: "auth.totp.reset".to_owned(),
            target_kind: Some("user".to_owned()),
            target_id: Some(target_id),
            operation_id: None,
            outcome: Outcome::Ok,
            source_ip: None,
            // No credential material: ids and action only (NFR-02).
            detail: None,
        },
    )
    .await?;
    tx.commit().await?;
    Ok(ResetOutcome::Reset)
}

#[cfg(test)]
mod tests;
