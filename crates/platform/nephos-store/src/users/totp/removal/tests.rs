//! Tests for #592 (AUTH-04..06, NFR-02): transactional removal of local
//! TOTP credentials — self-disable and administrator reset. Fixtures seed
//! 0017's tables with raw SQL; disable tests use #590's fake verifier.

use super::*;
use crate::users::totp::DIGEST_LEN;
use crate::users::{NewSession, NewUser, TOKEN_HASH_LEN, create, create_session};
use crate::{Database, TestDatabase};
use base64::Engine as _;
use sqlx::PgPool;
use std::time::Duration;
use time::OffsetDateTime;

const HASH: &str = "$argon2id$v=19$m=19456,t=2,p=1$c29tZXNhbHRzb21lc2FsdA$\
                    9pXZ0m9K2q3r3H0hH1n2cQ3v0kZ1n3o5Q7s9u1w3y5A8";
const NEW_HASH: &str = "$argon2id$v=19$m=19456,t=2,p=1$YW5vdGhlcnNhbHRzb21l$c2FtZUxlbmd0aEhhc2hBZnRlclJlc2V0MDEyMzQ1Njc4OWFiY2Rl";

async fn fresh() -> Option<(TestDatabase, Database)> {
    let test = TestDatabase::new().await.ok()?;
    let db = Database::connect(test.url()).await.ok()?;
    Some((test, db))
}

fn new_user(username: &str) -> NewUser {
    NewUser {
        username: username.to_owned(),
        first_name: "First".to_owned(),
        last_name: "Last".to_owned(),
        email: None,
        is_admin: false,
        password_hash: Some(HASH.to_owned()),
        must_change: false,
    }
}

fn new_admin(username: &str) -> NewUser {
    NewUser {
        is_admin: true,
        ..new_user(username)
    }
}

/// An OIDC-only account: no `password_credentials` row (AUTH-01).
fn oidc_user(username: &str) -> NewUser {
    NewUser {
        password_hash: None,
        ..new_user(username)
    }
}

fn token(tag: u8) -> Vec<u8> {
    vec![tag; TOKEN_HASH_LEN]
}

/// A store with test-controlled keys: `disable_totp` reads the `put` seeds.
fn secret_store() -> SecretStore {
    let key = base64::engine::general_purpose::STANDARD.encode([0xAB; 32]);
    let json = format!(r#"{{"version": 1, "active_key_id": "k1", "keys": {{"k1": "{key}"}}}}"#);
    SecretStore::from_json(json.as_bytes()).expect("test key file")
}

/// The fake verifier: a fixed step; the store enforces freshness itself.
fn step_verifier(step: u64) -> impl Fn(&Attempt<'_>) -> Verdict {
    move |_| Verdict::OtpStep(step)
}

async fn try_disable(
    pool: &PgPool,
    store: &SecretStore,
    user_id: Uuid,
    session: &[u8],
    hash: &str,
    factor: Factor<'_>,
    verifier: impl Fn(&Attempt<'_>) -> Verdict,
) -> DisableOutcome {
    disable_totp(pool, store, user_id, session, hash, factor, verifier)
        .await
        .expect("disable")
}

async fn try_reset(pool: &PgPool, actor: Uuid, session: &[u8], target: Uuid) -> ResetOutcome {
    reset_totp(pool, actor, session, target)
        .await
        .expect("reset")
}

async fn seed_session(pool: &PgPool, user_id: Uuid, token_hash: &[u8]) {
    create_session(
        pool,
        &NewSession {
            token_hash,
            user_id,
            source_ip: None,
            user_agent: None,
            expires_at: OffsetDateTime::now_utc() + time::Duration::hours(1),
        },
        "password",
        None,
    )
    .await
    .expect("session");
}

async fn seed_api_token(pool: &PgPool, user_id: Uuid, token_hash: &[u8], name: &str) {
    sqlx::query(
        "insert into api_tokens (user_id, name, token_hash, expires_at) \
                 values ($1, $2, $3, now() + interval '30 days')",
    )
    .bind(user_id)
    .bind(name)
    .bind(token_hash)
    .execute(pool)
    .await
    .expect("api token");
}

/// A raw `secrets` row (sibling tests' helper); the disable fixtures
/// instead use `SecretStore::put`.
async fn insert_secret(pool: &PgPool, tag: u8) -> Uuid {
    sqlx::query_scalar(
        "insert into secrets (purpose, key_id, nonce, ciphertext) \
         values ('totp', 'test', decode($1, 'hex'), $2) returning id",
    )
    .bind(format!("{tag:02x}").repeat(24))
    .bind(vec![tag; 32])
    .fetch_one(pool)
    .await
    .expect("secret row")
}

async fn count(pool: &PgPool, sql: &'static str, bind: Uuid) -> i64 {
    sqlx::query_scalar(sql)
        .bind(bind)
        .fetch_one(pool)
        .await
        .expect("count")
}

async fn session_count(pool: &PgPool, user_id: Uuid) -> i64 {
    count(
        pool,
        "select count(*) from sessions where user_id = $1",
        user_id,
    )
    .await
}

async fn enrolment_count(pool: &PgPool, user_id: Uuid) -> i64 {
    count(
        pool,
        "select count(*) from totp_enrolments where user_id = $1",
        user_id,
    )
    .await
}

async fn challenge_count(pool: &PgPool, user_id: Uuid) -> i64 {
    count(
        pool,
        "select count(*) from totp_login_challenges where user_id = $1",
        user_id,
    )
    .await
}

async fn recovery_count(pool: &PgPool, user_id: Uuid) -> i64 {
    count(
        pool,
        "select count(*) from totp_recovery_codes where user_id = $1",
        user_id,
    )
    .await
}

async fn secret_count(pool: &PgPool, secret: Uuid) -> i64 {
    count(pool, "select count(*) from secrets where id = $1", secret).await
}

async fn token_counts(pool: &PgPool, user_id: Uuid) -> (i64, i64) {
    let total: i64 = count(
        pool,
        "select count(*) from api_tokens where user_id = $1",
        user_id,
    )
    .await;
    let unrevoked: i64 = count(
        pool,
        "select count(*) from api_tokens where user_id = $1 and revoked_at is null",
        user_id,
    )
    .await;
    (total, unrevoked)
}

async fn factor_link(pool: &PgPool, user_id: Uuid) -> (Option<Uuid>, Option<i64>) {
    sqlx::query_as("select totp_secret_id, totp_last_used_step from users where id = $1")
        .bind(user_id)
        .fetch_one(pool)
        .await
        .expect("user row")
}

/// `(actor_id, target_id, outcome, detail)` for one action.
async fn audit_rows(
    pool: &PgPool,
    action: &str,
) -> Vec<(
    Option<Uuid>,
    Option<Uuid>,
    String,
    Option<serde_json::Value>,
)> {
    sqlx::query_as("select actor_id, target_id, outcome, detail from audit_log where action = $1")
        .bind(action)
        .fetch_all(pool)
        .await
        .expect("audit rows")
}

async fn audit_count(pool: &PgPool, action: &str, target: Uuid) -> i64 {
    let (n,): (i64,) =
        sqlx::query_as("select count(*) from audit_log where action = $1 and target_id = $2")
            .bind(action)
            .bind(target)
            .fetch_one(pool)
            .await
            .expect("audit count");
    n
}

async fn wait_for_locks(pool: &PgPool, expected: i64) {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let waiting: i64 = sqlx::query_scalar(
                "select count(*) from pg_stat_activity \
                 where datname = current_database() and wait_event_type = 'Lock'",
            )
            .fetch_one(pool)
            .await
            .expect("count lock waiters");
            if waiting == expected {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("operations reached their locks");
}

/// The full factor fixture, checked as `present` (untouched) or `gone`
/// (all its state removed; the token row survives revoked).
async fn assert_factor_fixture(
    pool: &PgPool,
    user_id: Uuid,
    active_seed: Uuid,
    pending_seed: Uuid,
    gone: bool,
) {
    let n = i64::from(!gone);
    let want = if gone {
        (None, None)
    } else {
        (Some(active_seed), Some(7))
    };
    assert_eq!(factor_link(pool, user_id).await, want);
    assert_eq!(enrolment_count(pool, user_id).await, n);
    assert_eq!(challenge_count(pool, user_id).await, n);
    assert_eq!(recovery_count(pool, user_id).await, n);
    assert_eq!(secret_count(pool, active_seed).await, n);
    assert_eq!(secret_count(pool, pending_seed).await, n);
    assert_eq!(session_count(pool, user_id).await, 2 * n);
    assert_eq!(token_counts(pool, user_id).await, (1, n));
}

/// The full factor fixture for one user (active seed at step 7, pending
/// enrolment + seed, challenge, recovery code, two sessions, one token).
async fn seed_full_factor_state(
    pool: &PgPool,
    store: &SecretStore,
    user_id: Uuid,
    tag: u8,
) -> (Uuid, Uuid) {
    let active_seed = store
        .put(pool, "totp", &[tag.wrapping_mul(2); 20])
        .await
        .expect("active seed");
    let pending_seed = store
        .put(pool, "totp", &[tag.wrapping_mul(3); 20])
        .await
        .expect("pending seed");
    sqlx::query("update users set totp_secret_id = $2, totp_last_used_step = 7 where id = $1")
        .bind(user_id)
        .bind(active_seed.as_uuid())
        .execute(pool)
        .await
        .expect("active seed link");
    sqlx::query(
        "insert into totp_enrolments (user_id, session_hash, secret_id, expires_at) \
         values ($1, $2, $3, now() + interval '10 minutes')",
    )
    .bind(user_id)
    .bind(token(tag.wrapping_add(10)))
    .bind(pending_seed.as_uuid())
    .execute(pool)
    .await
    .expect("pending enrolment");
    sqlx::query(
        "insert into totp_login_challenges (user_id, token_hash, expires_at) \
         values ($1, $2, now() + interval '5 minutes')",
    )
    .bind(user_id)
    .bind(token(tag.wrapping_add(20)))
    .execute(pool)
    .await
    .expect("login challenge");
    sqlx::query("insert into totp_recovery_codes (user_id, code_hash) values ($1, $2)")
        .bind(user_id)
        .bind(token(tag.wrapping_add(30)))
        .execute(pool)
        .await
        .expect("recovery code");
    seed_session(pool, user_id, &token(tag.wrapping_add(1))).await;
    seed_session(pool, user_id, &token(tag.wrapping_add(2))).await;
    seed_api_token(pool, user_id, &token(tag.wrapping_add(40)), "script").await;
    (active_seed.as_uuid(), pending_seed.as_uuid())
}

/// CONTRACT 1 — self-disable validates before mutating and removes
/// everything in one audited transaction: a wrong hash and a replayed
/// code change no row; a fresh code removes all factor state with
/// exactly one `auth.totp.disable` audit (actor+target, no secrets).
#[tokio::test]
async fn disable_validates_and_removes_all_factor_state() {
    let Some((_test, db)) = fresh().await else {
        return;
    };
    let pool = db.pool();
    let store = secret_store();
    let user = create(pool, None, &new_user("self-disable"))
        .await
        .expect("user");
    let (active_seed, pending_seed) = seed_full_factor_state(pool, &store, user.id, 1).await;

    // The WRONG password hash: rejected under the lock, nothing mutates.
    let out = try_disable(
        pool,
        &store,
        user.id,
        &token(2),
        NEW_HASH,
        Factor::Otp("123456"),
        step_verifier(8),
    )
    .await;
    assert_eq!(
        out,
        DisableOutcome::Rejected,
        "the stale hash disables nothing"
    );
    assert_factor_fixture(pool, user.id, active_seed, pending_seed, false).await;

    // A REPLAYED code (step ≤ saved) is rejected with no mutation.
    for step in [7u64, 6] {
        let out = try_disable(
            pool,
            &store,
            user.id,
            &token(2),
            HASH,
            Factor::Otp("000000"),
            step_verifier(step),
        )
        .await;
        assert_eq!(out, DisableOutcome::Rejected, "step {step} is a replay");
        assert_factor_fixture(pool, user.id, active_seed, pending_seed, false).await;
    }

    // Recovery codes are for sign-in ONLY: never accepted here.
    let out = try_disable(
        pool,
        &store,
        user.id,
        &token(2),
        HASH,
        Factor::Recovery("deadbeef"),
        step_verifier(99),
    )
    .await;
    assert_eq!(out, DisableOutcome::Rejected);
    let out = try_disable(
        pool,
        &store,
        user.id,
        &token(2),
        HASH,
        Factor::Otp("123456"),
        |_| Verdict::Recovery([9; DIGEST_LEN]),
    )
    .await;
    assert_eq!(out, DisableOutcome::Rejected);
    assert_factor_fixture(pool, user.id, active_seed, pending_seed, false).await;

    // The shared limiter said wait (the verifier rechecks it).
    let out = try_disable(
        pool,
        &store,
        user.id,
        &token(2),
        HASH,
        Factor::Otp("123456"),
        |_| Verdict::Throttled {
            retry_after: time::Duration::seconds(30),
        },
    )
    .await;
    assert!(matches!(out, DisableOutcome::Throttled { .. }));
    assert_factor_fixture(pool, user.id, active_seed, pending_seed, false).await;

    // A FRESH code: one transaction removes everything and audits once.
    let out = try_disable(
        pool,
        &store,
        user.id,
        &token(2),
        HASH,
        Factor::Otp("654321"),
        step_verifier(8),
    )
    .await;
    assert_eq!(out, DisableOutcome::Disabled);
    assert_factor_fixture(pool, user.id, active_seed, pending_seed, true).await;
    let rows = audit_rows(pool, "auth.totp.disable").await;
    assert_eq!(rows.len(), 1, "exactly one audit");
    let (actor_id, target_id, outcome, detail) = &rows[0];
    assert_eq!(*actor_id, Some(user.id));
    assert_eq!(*target_id, Some(user.id));
    assert_eq!(outcome.as_str(), "ok");
    assert!(detail.is_none(), "no credential material in the audit");

    // Already off: a live session and a fresh code meet a CONFLICT.
    seed_session(pool, user.id, &token(9)).await;
    let out = try_disable(
        pool,
        &store,
        user.id,
        &token(9),
        HASH,
        Factor::Otp("111111"),
        step_verifier(1),
    )
    .await;
    assert_eq!(out, DisableOutcome::Conflict);
    assert_eq!(
        audit_rows(pool, "auth.totp.disable").await.len(),
        1,
        "the conflict audits nothing"
    );
}

/// CONTRACT 2 — admin reset rechecks the actor when writing and is
/// repeatable: self/unknown/OIDC-only/disabled/demoted/expired actors are
/// refused; active and pending-only targets reset; a retry is a no-op
/// with one audit total and no revocation.
#[tokio::test]
async fn admin_reset_rechecks_roles_and_is_repeatable() {
    let Some((_test, db)) = fresh().await else {
        return;
    };
    let pool = db.pool();
    let admin = create(pool, None, &new_admin("root-reset"))
        .await
        .expect("admin");
    seed_session(pool, admin.id, &token(1)).await;

    // SELF reset: forbidden before anything else.
    assert_eq!(
        try_reset(pool, admin.id, &token(1), admin.id).await,
        ResetOutcome::Forbidden
    );

    // UNKNOWN target: missing.
    assert_eq!(
        try_reset(pool, admin.id, &token(1), Uuid::now_v7()).await,
        ResetOutcome::Missing
    );

    // OIDC-only target: no local factor to reset.
    let oidc = create(pool, None, &oidc_user("oidc-only"))
        .await
        .expect("oidc user");
    assert_eq!(
        try_reset(pool, admin.id, &token(1), oidc.id).await,
        ResetOutcome::Conflict
    );

    // DISABLED actor: forbidden.
    let disabled = create(pool, None, &new_admin("disabled-admin"))
        .await
        .expect("user");
    seed_session(pool, disabled.id, &token(2)).await;
    sqlx::query("update users set disabled_at = now() where id = $1")
        .bind(disabled.id)
        .execute(pool)
        .await
        .expect("disable");
    assert_eq!(
        try_reset(pool, disabled.id, &token(2), admin.id).await,
        ResetOutcome::Forbidden
    );

    // DEMOTED actor (admin revoked): forbidden.
    let commoner = create(pool, None, &new_user("commoner"))
        .await
        .expect("user");
    seed_session(pool, commoner.id, &token(3)).await;
    assert_eq!(
        try_reset(pool, commoner.id, &token(3), admin.id).await,
        ResetOutcome::Forbidden
    );

    // EXPIRED actor session: forbidden.
    let stale = create(pool, None, &new_admin("stale-admin"))
        .await
        .expect("user");
    sqlx::query(
        "insert into sessions (token_hash, user_id, method, created_at, expires_at) \
         values ($1, $2, 'password', now() - interval '2 hours', now() - interval '1 hour')",
    )
    .bind(token(4))
    .bind(stale.id)
    .execute(pool)
    .await
    .expect("expired session");
    assert_eq!(
        try_reset(pool, stale.id, &token(4), admin.id).await,
        ResetOutcome::Forbidden
    );
    assert!(
        audit_rows(pool, "auth.totp.reset").await.is_empty(),
        "no refusal writes an audit row"
    );

    // An ACTIVE-factor target: reset clears the factor, revokes every
    // target session and token, and audits once with actor and target.
    let target = create(pool, None, &new_user("target-active"))
        .await
        .expect("user");
    let active_seed = insert_secret(pool, 50).await;
    sqlx::query("update users set totp_secret_id = $2, totp_last_used_step = 3 where id = $1")
        .bind(target.id)
        .bind(active_seed)
        .execute(pool)
        .await
        .expect("active seed link");
    seed_session(pool, target.id, &token(10)).await;
    seed_session(pool, target.id, &token(11)).await;
    seed_api_token(pool, target.id, &token(12), "script").await;
    assert_eq!(
        try_reset(pool, admin.id, &token(1), target.id).await,
        ResetOutcome::Reset
    );
    assert_eq!(factor_link(pool, target.id).await, (None, None));
    assert_eq!(
        secret_count(pool, active_seed).await,
        0,
        "the active seed row is deleted"
    );
    assert_eq!(session_count(pool, target.id).await, 0);
    assert_eq!(token_counts(pool, target.id).await, (1, 0));
    assert_eq!(audit_count(pool, "auth.totp.reset", target.id).await, 1);
    let rows = audit_rows(pool, "auth.totp.reset").await;
    let (actor_id, target_id, outcome, detail) = rows
        .iter()
        .find(|(_, t, _, _)| *t == Some(target.id))
        .expect("the target's audit row");
    assert_eq!(*actor_id, Some(admin.id));
    assert_eq!(*target_id, Some(target.id));
    assert_eq!(outcome.as_str(), "ok");
    assert!(detail.is_none(), "no credential material in the audit");

    // RETRY after a successful reset: a NO-OP — no second audit, no
    // revocation, not even of credentials created after the reset.
    seed_session(pool, target.id, &token(20)).await;
    seed_api_token(pool, target.id, &token(21), "second").await;
    assert_eq!(
        try_reset(pool, admin.id, &token(1), target.id).await,
        ResetOutcome::NoOp
    );
    assert_eq!(
        session_count(pool, target.id).await,
        1,
        "the no-op revoked the new session"
    );
    assert_eq!(token_counts(pool, target.id).await, (2, 1));
    assert_eq!(
        audit_count(pool, "auth.totp.reset", target.id).await,
        1,
        "exactly one audit total"
    );

    // A PENDING-ONLY target: the enrolment, its seed and challenge go;
    // the retry is a no-op with one audit total.
    let pending_only = create(pool, None, &new_user("target-pending"))
        .await
        .expect("user");
    let pending_seed = insert_secret(pool, 60).await;
    sqlx::query(
        "insert into totp_enrolments (user_id, session_hash, secret_id, expires_at) \
         values ($1, $2, $3, now() + interval '10 minutes')",
    )
    .bind(pending_only.id)
    .bind(token(30))
    .bind(pending_seed)
    .execute(pool)
    .await
    .expect("pending enrolment");
    sqlx::query(
        "insert into totp_login_challenges (user_id, token_hash, expires_at) \
         values ($1, $2, now() + interval '5 minutes')",
    )
    .bind(pending_only.id)
    .bind(token(31))
    .execute(pool)
    .await
    .expect("login challenge");
    seed_session(pool, pending_only.id, &token(32)).await;
    assert_eq!(
        try_reset(pool, admin.id, &token(1), pending_only.id).await,
        ResetOutcome::Reset
    );
    assert_eq!(enrolment_count(pool, pending_only.id).await, 0);
    assert_eq!(challenge_count(pool, pending_only.id).await, 0);
    assert_eq!(secret_count(pool, pending_seed).await, 0);
    assert_eq!(session_count(pool, pending_only.id).await, 0);
    assert_eq!(
        try_reset(pool, admin.id, &token(1), pending_only.id).await,
        ResetOutcome::NoOp
    );
    assert_eq!(
        audit_count(pool, "auth.totp.reset", pending_only.id).await,
        1,
        "the pending-only reset audits exactly once"
    );
    assert_eq!(
        audit_rows(pool, "auth.totp.reset").await.len(),
        2,
        "two targets, two audits, no extras"
    );
}

/// CONTRACT 3 — the reset locks in UUID order and its transaction is all
/// or nothing: concurrent opposite-direction resets of the same pair
/// complete without deadlock; a mid-transaction failure (injected after
/// the audit insert) rolls back BOTH credential state and audit.
#[tokio::test]
async fn admin_reset_uses_ordered_locks() {
    // 1. Two administrators with live sessions and active factors reset
    //    EACH OTHER concurrently. A gate holds the LOWER id's row lock, so
    //    both operations queue on the same lock when it releases: an
    //    actor-first (unordered) scheme deadlocks here; UUID order does not.
    let Some((_test, db)) = fresh().await else {
        return;
    };
    let pool = db.pool();
    let a = create(pool, None, &new_admin("alpha"))
        .await
        .expect("admin a");
    let b = create(pool, None, &new_admin("bravo"))
        .await
        .expect("admin b");
    seed_session(pool, a.id, &token(1)).await;
    seed_session(pool, b.id, &token(2)).await;
    for (user, tag) in [(a.id, 70u8), (b.id, 80)] {
        let seed = insert_secret(pool, tag).await;
        sqlx::query("update users set totp_secret_id = $2, totp_last_used_step = 2 where id = $1")
            .bind(user)
            .bind(seed)
            .execute(pool)
            .await
            .expect("active seed link");
    }
    let (low, _high) = if a.id < b.id {
        (a.id, b.id)
    } else {
        (b.id, a.id)
    };
    let mut gate = pool.begin().await.expect("gate");
    sqlx::query("select id from users where id = $1 for update")
        .bind(low)
        .execute(&mut *gate)
        .await
        .expect("hold the lower lock");
    let reset_a = {
        let (pool, a_id, b_id, session) = (pool.clone(), a.id, b.id, token(1));
        tokio::spawn(async move { reset_totp(&pool, a_id, &session, b_id).await })
    };
    let reset_b = {
        let (pool, b_id, a_id, session) = (pool.clone(), b.id, a.id, token(2));
        tokio::spawn(async move { reset_totp(&pool, b_id, &session, a_id).await })
    };
    wait_for_locks(pool, 2).await;
    gate.commit().await.expect("release the queued resets");
    let (one, two) = tokio::join!(
        tokio::time::timeout(Duration::from_secs(30), reset_a),
        tokio::time::timeout(Duration::from_secs(30), reset_b),
    );
    let one = one
        .expect("a's reset finished within the timeout (no deadlock)")
        .expect("a's task")
        .expect("a's reset");
    let two = two
        .expect("b's reset finished within the timeout (no deadlock)")
        .expect("b's task")
        .expect("b's reset");
    // Both completed — no deadlock — and exactly one wins: the winner
    // clears the loser's factor and revokes ALL of the loser's sessions,
    // so the loser's write-time recheck finds its own session dead and
    // answers Forbidden ("session end committed while this call queued").
    match (one, two) {
        (ResetOutcome::Reset, ResetOutcome::Forbidden) => {
            assert_eq!(factor_link(pool, b.id).await, (None, None));
            assert!(
                factor_link(pool, a.id).await.0.is_some(),
                "the refused reset changed nothing"
            );
            assert_eq!(audit_count(pool, "auth.totp.reset", b.id).await, 1);
            assert_eq!(audit_count(pool, "auth.totp.reset", a.id).await, 0);
        }
        (ResetOutcome::Forbidden, ResetOutcome::Reset) => {
            assert_eq!(factor_link(pool, a.id).await, (None, None));
            assert!(
                factor_link(pool, b.id).await.0.is_some(),
                "the refused reset changed nothing"
            );
            assert_eq!(audit_count(pool, "auth.totp.reset", a.id).await, 1);
            assert_eq!(audit_count(pool, "auth.totp.reset", b.id).await, 0);
        }
        (left, right) => panic!("exactly one mutual reset wins: a={left:?} b={right:?}"),
    }

    // 2. A failed reset rolls back BOTH halves: the injected trigger
    //    raises AFTER the audit insert succeeded in the transaction, so
    //    the audit row must vanish with every credential write.
    let Some((_test, db)) = fresh().await else {
        return;
    };
    let pool = db.pool();
    let store = secret_store();
    let admin = create(pool, None, &new_admin("rollback-admin"))
        .await
        .expect("admin");
    seed_session(pool, admin.id, &token(1)).await;
    let target = create(pool, None, &new_user("rollback-target"))
        .await
        .expect("user");
    let (active_seed, pending_seed) = seed_full_factor_state(pool, &store, target.id, 90).await;
    sqlx::raw_sql(
        "create function fail_audit_write() returns trigger language plpgsql as $$ \
         begin raise exception 'injected mid-transaction failure'; end; $$; \
         create trigger fail_audit after insert on audit_log \
         for each row execute function fail_audit_write()",
    )
    .execute(pool)
    .await
    .expect("inject the failure");
    let err = reset_totp(pool, admin.id, &token(1), target.id)
        .await
        .expect_err("the reset must fail mid-transaction");
    assert!(
        err.to_string().contains("injected"),
        "the injected failure surfaces: {err}"
    );
    // Credential state: every row the transaction touched is back.
    assert_eq!(
        factor_link(pool, target.id).await,
        (Some(active_seed), Some(7))
    );
    assert_eq!(enrolment_count(pool, target.id).await, 1);
    assert_eq!(challenge_count(pool, target.id).await, 1);
    assert_eq!(recovery_count(pool, target.id).await, 1);
    assert_eq!(secret_count(pool, active_seed).await, 1);
    assert_eq!(secret_count(pool, pending_seed).await, 1);
    assert_eq!(session_count(pool, target.id).await, 2);
    assert_eq!(token_counts(pool, target.id).await, (1, 1));
    // Audit state: the row the transaction wrote — and the one that never
    // got to commit — are both absent.
    assert!(audit_rows(pool, "auth.totp.reset").await.is_empty());
    // And the reset still succeeds once the injected failure is gone:
    // nothing was left half-done.
    sqlx::query("drop trigger fail_audit on audit_log")
        .execute(pool)
        .await
        .expect("drop the trigger");
    assert_eq!(
        try_reset(pool, admin.id, &token(1), target.id).await,
        ResetOutcome::Reset
    );
    assert_eq!(audit_count(pool, "auth.totp.reset", target.id).await, 1);
}
