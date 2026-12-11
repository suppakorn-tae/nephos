//! Tests for #591 (AUTH-05, AUTH-06, NFR-02): the session-bound pending
//! enrolment, its atomic promotion and rotation, and its failure cap. The
//! fixtures seed 0017's tables through the public operations and raw SQL
//! that respects every check constraint; the fake verifier stands in for
//! `nephos-api`.

use super::*;
use crate::audit::AuditEntry;
use crate::users::{NewUser, create, create_api_token, create_session, set_password};
use crate::{Database, TestDatabase};
use base64::Engine as _;
use time::OffsetDateTime;

const HASH: &str = "$argon2id$v=19$m=19456,t=2,p=1$c29tZXNhbHRzb21lc2FsdA$\
                    9pXZ0m9K2q3r3H0hH1n2cQ3v0kZ1n3o5Q7s9u1w3y5A8";
const NEW_HASH: &str = "$argon2id$v=19$m=19456,t=2,p=1$YW5vdGhlcnNhbHRzb21l$c2FtZUxlbmd0aEhhc2hBZnRlclJlc2V0MDEyMzQ1Njc4OWFiY2Rl";

/// A fresh seed; any 20 bytes stand in for the CSPRNG output.
const SEED: [u8; SEED_LEN] = [0x5a; SEED_LEN];
/// The second seed, for the replace test.
const SEED2: [u8; SEED_LEN] = [0x6b; SEED_LEN];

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

fn token(tag: u8) -> Vec<u8> {
    vec![tag; TOKEN_HASH_LEN]
}

fn session(user_id: Uuid, token_hash: &[u8]) -> NewSession<'_> {
    NewSession {
        token_hash,
        user_id,
        source_ip: None,
        user_agent: None,
        expires_at: OffsetDateTime::now_utc() + time::Duration::hours(1),
    }
}

/// A store whose keys the tests control, so the operations can read back
/// the seed they wrote with `put_in_tx`.
fn secret_store() -> SecretStore {
    let key = base64::engine::general_purpose::STANDARD.encode([0xAB; 32]);
    let json = format!(r#"{{"version": 1, "active_key_id": "k1", "keys": {{"k1": "{key}"}}}}"#);
    SecretStore::from_json(json.as_bytes()).expect("test key file")
}

/// Ten SHA-256-shaped recovery digests, tagged so a test can assert the
/// exact rows persisted.
fn recovery_digests(tag: u8) -> Vec<[u8; DIGEST_LEN]> {
    (0..RECOVERY_COUNT)
        .map(|i| [tag.wrapping_add(i as u8); DIGEST_LEN])
        .collect()
}

/// The verifier `nephos-api` would supply: the code matches and the step
/// advances past the saved one.
fn accept_verifier(code: &'static str) -> impl Fn(&Attempt<'_>) -> Verdict {
    move |attempt: &Attempt<'_>| match attempt.factor {
        Factor::Otp(submitted) if submitted == code => Verdict::OtpStep(attempt.saved_step + 1),
        _ => Verdict::Reject,
    }
}

/// The verifier that never accepts: every code is wrong.
fn reject_verifier() -> impl Fn(&Attempt<'_>) -> Verdict {
    |_| Verdict::Reject
}

async fn enrolment_count(pool: &PgPool, user_id: Uuid) -> i64 {
    sqlx::query_scalar("select count(*) from totp_enrolments where user_id = $1")
        .bind(user_id)
        .fetch_one(pool)
        .await
        .expect("enrolment count")
}

async fn recovery_count(pool: &PgPool, user_id: Uuid) -> i64 {
    sqlx::query_scalar("select count(*) from totp_recovery_codes where user_id = $1")
        .bind(user_id)
        .fetch_one(pool)
        .await
        .expect("recovery count")
}

/// The encrypted seeds of the `totp` purpose in the whole database.
async fn seed_count(pool: &PgPool) -> i64 {
    sqlx::query_scalar("select count(*) from secrets where purpose = 'totp'")
        .fetch_one(pool)
        .await
        .expect("seed count")
}

async fn enrol_audit_count(pool: &PgPool, user_id: Uuid) -> i64 {
    sqlx::query_scalar(
        "select count(*) from audit_log where action = 'auth.totp.enrol' and target_id = $1",
    )
    .bind(user_id)
    .fetch_one(pool)
    .await
    .expect("audit count")
}

/// The pending enrolment's secret id, session binding and failure count.
async fn enrolment_state(pool: &PgPool, user_id: Uuid) -> (Uuid, Vec<u8>, i16) {
    sqlx::query_as::<_, (Uuid, Vec<u8>, i16)>(
        "select secret_id, session_hash, failures from totp_enrolments where user_id = $1",
    )
    .bind(user_id)
    .fetch_one(pool)
    .await
    .expect("enrolment state")
}

/// The account's linked seed and saved step (the 0017 null-pair).
async fn linked_state(pool: &PgPool, user_id: Uuid) -> (Option<Uuid>, Option<i64>) {
    sqlx::query_as::<_, (Option<Uuid>, Option<i64>)>(
        "select totp_secret_id, totp_last_used_step from users where id = $1",
    )
    .bind(user_id)
    .fetch_one(pool)
    .await
    .expect("linked state")
}

/// Done-when 1: the enrolment is session-bound — a DIFFERENT session, an
/// EXPIRED enrolment and an enrolment INVALIDATED BY PASSWORD CHANGE all
/// refuse to confirm; starting twice leaves only the newer seed.
#[tokio::test]
async fn enrol_is_session_bound() {
    // A different session cannot confirm, and an expired enrolment is stale.
    {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        let pool = db.pool();
        let store = secret_store();
        let user = create(pool, None, &new_user("bound-session"))
            .await
            .expect("user");
        create_session(pool, &session(user.id, &token(1)), "password", None)
            .await
            .expect("session A");
        create_session(pool, &session(user.id, &token(2)), "password", None)
            .await
            .expect("session B");
        // The status needs no session at all (a linked OIDC browser reads
        // its own status): available, not yet enabled.
        let status = totp_status(pool, user.id).await.expect("status");
        assert_eq!(
            status,
            TotpStatus {
                available: true,
                enabled: false
            },
            "password exists, nothing enrolled"
        );
        begin_totp_enrolment(pool, user.id, &token(1), HASH, &store, &SEED)
            .await
            .expect("begin");
        // Session B is live but did not begin the enrolment: stale.
        let outcome = confirm_totp_enrolment(
            pool,
            &store,
            user.id,
            &token(2),
            &session(user.id, &token(3)),
            &recovery_digests(1),
            Factor::Otp("654321"),
            accept_verifier("654321"),
        )
        .await
        .expect("confirm");
        assert!(
            matches!(outcome, ConfirmEnrolmentOutcome::Stale),
            "a different session cannot confirm: {outcome:?}"
        );
        // The refusal wrote nothing ...
        assert_eq!(
            enrolment_count(pool, user.id).await,
            1,
            "the enrolment survives"
        );
        // ... and once the ten minutes are up the enrolment is stale too.
        sqlx::query(
            "update totp_enrolments set expires_at = now() - interval '1 second' \
             where user_id = $1",
        )
        .bind(user.id)
        .execute(pool)
        .await
        .expect("expire");
        let outcome = confirm_totp_enrolment(
            pool,
            &store,
            user.id,
            &token(1),
            &session(user.id, &token(3)),
            &recovery_digests(1),
            Factor::Otp("654321"),
            accept_verifier("654321"),
        )
        .await
        .expect("confirm");
        assert!(
            matches!(outcome, ConfirmEnrolmentOutcome::Stale),
            "an expired enrolment is stale: {outcome:?}"
        );
        assert_eq!(enrolment_count(pool, user.id).await, 1, "still unconsumed");
        assert!(
            !totp_status(pool, user.id).await.expect("status").enabled,
            "never promoted"
        );
    }
    // A password change invalidates the enrolment and deletes its seed
    // (#589's end_credentials path runs through set_password).
    {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        let pool = db.pool();
        let store = secret_store();
        let user = create(pool, None, &new_user("reset-bound"))
            .await
            .expect("user");
        create_session(pool, &session(user.id, &token(1)), "password", None)
            .await
            .expect("session");
        begin_totp_enrolment(pool, user.id, &token(1), HASH, &store, &SEED)
            .await
            .expect("begin");
        set_password(pool, user.id, NEW_HASH, false)
            .await
            .expect("reset");
        let outcome = confirm_totp_enrolment(
            pool,
            &store,
            user.id,
            &token(1),
            &session(user.id, &token(2)),
            &recovery_digests(1),
            Factor::Otp("654321"),
            accept_verifier("654321"),
        )
        .await
        .expect("confirm");
        assert!(
            matches!(outcome, ConfirmEnrolmentOutcome::Stale),
            "the reset removed the enrolment: {outcome:?}"
        );
        assert_eq!(
            enrolment_count(pool, user.id).await,
            0,
            "the enrolment is gone"
        );
        assert_eq!(
            seed_count(pool).await,
            0,
            "the pending seed was deleted with it"
        );
        assert_eq!(
            recovery_count(pool, user.id).await,
            0,
            "nothing was persisted"
        );
        assert!(
            !totp_status(pool, user.id).await.expect("status").enabled,
            "the reset left the account unenrolled"
        );
    }
    // Starting twice REPLACES the pending enrolment: only the newer
    // encrypted seed exists, and the account is still unenrolled.
    {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        let pool = db.pool();
        let store = secret_store();
        let user = create(pool, None, &new_user("twice")).await.expect("user");
        create_session(pool, &session(user.id, &token(1)), "password", None)
            .await
            .expect("session");
        begin_totp_enrolment(pool, user.id, &token(1), HASH, &store, &SEED)
            .await
            .expect("begin");
        let (first, _, _) = enrolment_state(pool, user.id).await;
        assert_eq!(seed_count(pool).await, 1, "one pending seed");
        begin_totp_enrolment(pool, user.id, &token(1), HASH, &store, &SEED2)
            .await
            .expect("begin again");
        let (second, bound, failures) = enrolment_state(pool, user.id).await;
        assert_ne!(first, second, "a fresh seed row");
        assert_eq!(bound, token(1), "still bound to the initiating session");
        assert_eq!(failures, 0, "the failure count restarted");
        assert_eq!(
            enrolment_count(pool, user.id).await,
            1,
            "one pending enrolment"
        );
        assert_eq!(seed_count(pool).await, 1, "only the newer seed exists");
        // The old seed row is gone; the bound one decrypts to the new seed.
        assert!(
            matches!(
                store.get(pool, SecretId::from_uuid(first)).await,
                Err(crate::secrets::Error::NotFound(_))
            ),
            "the replaced seed was deleted"
        );
        let plaintext = store
            .get(pool, SecretId::from_uuid(second))
            .await
            .expect("the new seed");
        assert_eq!(
            plaintext.expose(),
            &SEED2[..],
            "the newer seed is the live one"
        );
        assert!(
            !totp_status(pool, user.id).await.expect("status").enabled,
            "still unenrolled"
        );
    }
}

/// Done-when 2: the promotion is atomic — the SAME seed row is linked, the
/// step and the ten digests are saved, the previous sessions and tokens
/// end, exactly one safe audit row appears, and a forced session-insert
/// failure rolls ALL of it back.
#[tokio::test]
async fn enrol_promotes_and_rotates_atomically() {
    // The happy path.
    {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        let pool = db.pool();
        let store = secret_store();
        let user = create(pool, None, &new_user("promote"))
            .await
            .expect("user");
        create_session(pool, &session(user.id, &token(1)), "password", None)
            .await
            .expect("initiating session");
        create_session(pool, &session(user.id, &token(2)), "password", None)
            .await
            .expect("older session");
        create_api_token(pool, user.id, &token(1), "old", &token(9), 30)
            .await
            .expect("token");
        begin_totp_enrolment(pool, user.id, &token(1), HASH, &store, &SEED)
            .await
            .expect("begin");
        let (pending_secret, bound, _) = enrolment_state(pool, user.id).await;
        assert_eq!(bound, token(1), "bound to the initiating session");
        let outcome = confirm_totp_enrolment(
            pool,
            &store,
            user.id,
            &token(1),
            &session(user.id, &token(3)),
            &recovery_digests(7),
            Factor::Otp("654321"),
            accept_verifier("654321"),
        )
        .await
        .expect("confirm");
        let ConfirmEnrolmentOutcome::Enrolled(user_row) = outcome else {
            panic!("the promotion succeeds: {outcome:?}");
        };
        assert_eq!(user_row.id, user.id, "the committed user comes back");
        // The SAME encrypted row is linked — id unchanged, never copied.
        let (linked, step) = linked_state(pool, user.id).await;
        assert_eq!(linked, Some(pending_secret), "the same row was linked");
        assert_eq!(step, Some(1), "the confirmation step is saved");
        assert_eq!(
            seed_count(pool).await,
            1,
            "still exactly one encrypted seed"
        );
        let plaintext = store
            .get(pool, SecretId::from_uuid(pending_secret))
            .await
            .expect("the linked seed");
        assert_eq!(
            plaintext.expose(),
            &SEED[..],
            "the original ciphertext, intact"
        );
        // Exactly the ten supplied digests — ciphertext and digests only,
        // no plaintext anywhere.
        assert_eq!(recovery_count(pool, user.id).await, 10, "ten digests");
        let stored: Vec<Vec<u8>> = sqlx::query_scalar(
            "select code_hash from totp_recovery_codes where user_id = $1 order by code_hash",
        )
        .bind(user.id)
        .fetch_all(pool)
        .await
        .expect("digests");
        let mut expected: Vec<Vec<u8>> = recovery_digests(7)
            .into_iter()
            .map(|d| d.to_vec())
            .collect();
        expected.sort();
        assert_eq!(stored, expected, "exactly the caller-supplied digests");
        // The enrolment row is gone; the seed now sits behind users only.
        assert_eq!(
            enrolment_count(pool, user.id).await,
            0,
            "unlinked after promotion"
        );
        // The previous sessions end; the new one carries totp_verified_at.
        let sessions: i64 = sqlx::query_scalar("select count(*) from sessions where user_id = $1")
            .bind(user.id)
            .fetch_one(pool)
            .await
            .expect("sessions");
        assert_eq!(sessions, 1, "the initiating and older sessions ended");
        let verified: Option<OffsetDateTime> =
            sqlx::query_scalar("select totp_verified_at from sessions where token_hash = $1")
                .bind(token(3))
                .fetch_one(pool)
                .await
                .expect("verified");
        assert!(verified.is_some(), "the new session is TOTP-verified");
        // The existing token is revoked.
        let revoked: i64 = sqlx::query_scalar(
            "select count(*) from api_tokens where user_id = $1 and revoked_at is not null",
        )
        .bind(user.id)
        .fetch_one(pool)
        .await
        .expect("revoked");
        assert_eq!(revoked, 1, "the token was revoked");
        // Exactly ONE safe audit row: actor and target, no credential material.
        let audits: Vec<AuditEntry> = sqlx::query_as(
            "select id, at, actor_kind, actor_id, actor_name, project_id, action, \
             target_kind, target_id, operation_id, outcome, source_ip, detail \
             from audit_log \
             where action = 'auth.totp.enrol' and target_id = $1",
        )
        .bind(user.id)
        .fetch_all(pool)
        .await
        .expect("audit");
        assert_eq!(audits.len(), 1, "exactly one audit row");
        assert_eq!(audits[0].actor_id, Some(user.id), "the actor");
        assert_eq!(audits[0].target_id, Some(user.id), "the target");
        assert_eq!(audits[0].actor_name, "promote", "the actor's name");
        assert_eq!(audits[0].outcome, "ok", "it happened");
        assert!(
            audits[0].detail.is_none(),
            "no credential material in the audit"
        );
        // The status now reports the account enrolled.
        assert!(
            totp_status(pool, user.id).await.expect("status").enabled,
            "enrolled"
        );
    }
    // A forced session-insert failure rolls ALL of it back.
    {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        let pool = db.pool();
        let store = secret_store();
        let user = create(pool, None, &new_user("rollback"))
            .await
            .expect("user");
        create_session(pool, &session(user.id, &token(1)), "password", None)
            .await
            .expect("initiating session");
        create_session(pool, &session(user.id, &token(2)), "password", None)
            .await
            .expect("older session");
        create_api_token(pool, user.id, &token(1), "old", &token(9), 30)
            .await
            .expect("token");
        begin_totp_enrolment(pool, user.id, &token(1), HASH, &store, &SEED)
            .await
            .expect("begin");
        let (pending_secret, _, _) = enrolment_state(pool, user.id).await;
        // expires_at in the past breaks the sessions check
        // (expires_at > created_at) — the same violation #590's tests use —
        // after the enrolment was unlinked, the seed linked and the
        // digests inserted inside the promotion transaction.
        let broken = NewSession {
            token_hash: &token(3),
            user_id: user.id,
            source_ip: None,
            user_agent: None,
            expires_at: OffsetDateTime::now_utc() - time::Duration::hours(1),
        };
        let result = confirm_totp_enrolment(
            pool,
            &store,
            user.id,
            &token(1),
            &broken,
            &recovery_digests(7),
            Factor::Otp("654321"),
            accept_verifier("654321"),
        )
        .await;
        assert!(
            result.is_err(),
            "the session-insert failure surfaces as Err"
        );
        // The enrolment is intact: same row, same binding, no failure counted.
        let (after, bound, failures) = enrolment_state(pool, user.id).await;
        assert_eq!(after, pending_secret, "the enrolment survived");
        assert_eq!(bound, token(1), "the binding is unchanged");
        assert_eq!(failures, 0, "the rollback counted no failure");
        // The seed is unlinked ...
        let (linked, step) = linked_state(pool, user.id).await;
        assert_eq!(linked, None, "the seed stayed unlinked");
        assert_eq!(step, None, "and no step was saved");
        // ... no recovery rows ...
        assert_eq!(recovery_count(pool, user.id).await, 0, "no recovery rows");
        // ... no audit ...
        assert_eq!(
            enrol_audit_count(pool, user.id).await,
            0,
            "the audit rolled back"
        );
        // ... and the old credentials are untouched.
        let sessions: i64 = sqlx::query_scalar("select count(*) from sessions where user_id = $1")
            .bind(user.id)
            .fetch_one(pool)
            .await
            .expect("sessions");
        assert_eq!(sessions, 2, "both old sessions survived");
        let revoked: i64 = sqlx::query_scalar(
            "select count(*) from api_tokens where user_id = $1 and revoked_at is not null",
        )
        .bind(user.id)
        .fetch_one(pool)
        .await
        .expect("revoked");
        assert_eq!(revoked, 0, "the token was not revoked");
        assert_eq!(seed_count(pool).await, 1, "the pending seed still exists");
        assert!(
            !totp_status(pool, user.id).await.expect("status").enabled,
            "still unenrolled"
        );
        // The enrolment is still usable: a valid confirmation promotes now.
        let outcome = confirm_totp_enrolment(
            pool,
            &store,
            user.id,
            &token(1),
            &session(user.id, &token(4)),
            &recovery_digests(7),
            Factor::Otp("654321"),
            accept_verifier("654321"),
        )
        .await
        .expect("confirm");
        assert!(
            matches!(outcome, ConfirmEnrolmentOutcome::Enrolled(_)),
            "the retry promotes: {outcome:?}"
        );
    }
}

/// Done-when 3: after five failed codes the next attempt returns the
/// remaining expiry interval (throttled), and the account stays
/// unenrolled with the failures frozen at the cap.
#[tokio::test]
async fn enrolment_failure_cap() {
    let Some((_test, db)) = fresh().await else {
        return;
    };
    let pool = db.pool();
    let store = secret_store();
    let user = create(pool, None, &new_user("failure-cap"))
        .await
        .expect("user");
    create_session(pool, &session(user.id, &token(1)), "password", None)
        .await
        .expect("session");
    begin_totp_enrolment(pool, user.id, &token(1), HASH, &store, &SEED)
        .await
        .expect("begin");
    let (secret, _, _) = enrolment_state(pool, user.id).await;
    // Five wrong codes commit ONLY the failure count.
    for expected in 1..=MAX_FAILURES {
        let outcome = confirm_totp_enrolment(
            pool,
            &store,
            user.id,
            &token(1),
            &session(user.id, &token(2)),
            &recovery_digests(3),
            Factor::Otp("000000"),
            reject_verifier(),
        )
        .await
        .expect("confirm");
        assert!(
            matches!(outcome, ConfirmEnrolmentOutcome::Invalid),
            "attempt {expected} is a plain failure: {outcome:?}"
        );
        let failures: i16 =
            sqlx::query_scalar("select failures from totp_enrolments where user_id = $1")
                .bind(user.id)
                .fetch_one(pool)
                .await
                .expect("failures");
        assert_eq!(failures, expected, "the failure count committed");
    }
    // The sixth attempt is throttled with the remaining interval.
    let outcome = confirm_totp_enrolment(
        pool,
        &store,
        user.id,
        &token(1),
        &session(user.id, &token(2)),
        &recovery_digests(3),
        Factor::Otp("000000"),
        reject_verifier(),
    )
    .await
    .expect("confirm");
    let ConfirmEnrolmentOutcome::Throttled { retry_after } = outcome else {
        panic!("the cap throttles: {outcome:?}");
    };
    assert!(
        retry_after > time::Duration::ZERO
            && retry_after <= time::Duration::seconds(ENROLMENT_TTL_SECS),
        "the remaining interval until expiry is carried: {retry_after:?}"
    );
    // The account is still unenrolled and the row is frozen at the cap.
    let (same, _, failures) = enrolment_state(pool, user.id).await;
    assert_eq!(same, secret, "the same pending seed");
    assert_eq!(failures, MAX_FAILURES, "the failures froze at the cap");
    let (linked, step) = linked_state(pool, user.id).await;
    assert_eq!(linked, None, "never promoted");
    assert_eq!(step, None, "no step saved");
    assert_eq!(recovery_count(pool, user.id).await, 0, "no recovery codes");
    assert_eq!(enrol_audit_count(pool, user.id).await, 0, "no audit row");
    // A seventh attempt stays throttled and writes nothing.
    let outcome = confirm_totp_enrolment(
        pool,
        &store,
        user.id,
        &token(1),
        &session(user.id, &token(2)),
        &recovery_digests(3),
        Factor::Otp("000000"),
        reject_verifier(),
    )
    .await
    .expect("confirm");
    assert!(
        matches!(outcome, ConfirmEnrolmentOutcome::Throttled { .. }),
        "still throttled: {outcome:?}"
    );
}
