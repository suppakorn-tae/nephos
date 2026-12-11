//! Tests for #590 (AUTH-05, AUTH-06, EP-08, NFR-02): the persisted
//! two-phase password sign-in. The factor logic is a fake verifier — the
//! store must be testable without `nephos-api` — and the fixtures seed
//! 0017's tables with raw SQL that respects every check constraint.

use super::*;
use crate::users::{NewUser, TOKEN_HASH_LEN, create, find_by_username};
use crate::{Database, TestDatabase};
use base64::Engine as _;
use std::sync::Arc;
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

/// A pending-token digest; any 32 bytes stand in for the SHA-256 the API
/// layer computes (the store only ever sees the digest).
fn digest(tag: u8) -> [u8; DIGEST_LEN] {
    [tag; DIGEST_LEN]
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

/// A store whose keys the tests control, so `complete_totp_login` can read
/// the seed it wrote with `put`.
fn secret_store() -> SecretStore {
    let key = base64::engine::general_purpose::STANDARD.encode([0xAB; 32]);
    let json = format!(r#"{{"version": 1, "active_key_id": "k1", "keys": {{"k1": "{key}"}}}}"#);
    SecretStore::from_json(json.as_bytes()).expect("test key file")
}

/// An enrolled user: the password credential plus an active encrypted seed
/// and `totp_last_used_step = 0` (0017's check keeps both set together).
async fn enrolled_user(pool: &PgPool, store: &SecretStore, username: &str) -> User {
    let user = create(pool, None, &new_user(username)).await.expect("user");
    let secret_id = store.put(pool, "totp", &[0x5a; 20]).await.expect("seed");
    sqlx::query("update users set totp_secret_id = $2, totp_last_used_step = 0 where id = $1")
        .bind(user.id)
        .bind(secret_id.as_uuid())
        .execute(pool)
        .await
        .expect("enrol");
    user
}

/// Seeds a challenge directly, for the fixtures that need a chosen TTL.
async fn seed_challenge(pool: &PgPool, user_id: Uuid, token_hash: &[u8], ttl_secs: i64) {
    sqlx::query(
        "insert into totp_login_challenges (user_id, token_hash, expires_at, failures) \
         values ($1, $2, now() + make_interval(secs => $3), 0)",
    )
    .bind(user_id)
    .bind(token_hash)
    .bind(ttl_secs)
    .execute(pool)
    .await
    .expect("challenge");
}

async fn count(pool: &PgPool, sql: &'static str, user_id: Uuid) -> i64 {
    sqlx::query_scalar(sql)
        .bind(user_id)
        .fetch_one(pool)
        .await
        .expect("count")
}

async fn challenge_count(pool: &PgPool, user_id: Uuid) -> i64 {
    count(
        pool,
        "select count(*) from totp_login_challenges where user_id = $1",
        user_id,
    )
    .await
}

async fn session_count(pool: &PgPool, user_id: Uuid) -> i64 {
    count(
        pool,
        "select count(*) from sessions where user_id = $1",
        user_id,
    )
    .await
}

/// The one challenge of a user: `(token_hash, failures, expires_at)`.
async fn challenge_row(pool: &PgPool, user_id: Uuid) -> (Vec<u8>, i16, OffsetDateTime) {
    sqlx::query_as(
        "select token_hash, failures, expires_at from totp_login_challenges where user_id = $1",
    )
    .bind(user_id)
    .fetch_one(pool)
    .await
    .expect("the one challenge")
}

async fn last_login(pool: &PgPool, username: &str) -> Option<OffsetDateTime> {
    find_by_username(pool, username)
        .await
        .expect("find")
        .expect("user")
        .last_login_at
}

/// The fake verifier: accepts one OTP code (answering a step strictly
/// greater than the saved one) or, in recovery mode, one fixed digest.
fn otp_verifier(code: &'static str) -> impl Fn(&Attempt<'_>) -> Verdict {
    move |attempt: &Attempt<'_>| match attempt.factor {
        Factor::Otp(submitted) if submitted == code => Verdict::OtpStep(attempt.saved_step + 1),
        _ => Verdict::Reject,
    }
}

fn recovery_verifier(digest: [u8; DIGEST_LEN]) -> impl Fn(&Attempt<'_>) -> Verdict {
    move |_: &Attempt<'_>| Verdict::Recovery(digest)
}

fn reject_verifier() -> impl Fn(&Attempt<'_>) -> Verdict {
    |_| Verdict::Reject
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

/// CONTRACT 1 — the recheck runs under the lock: a hash change or a
/// disable that lands while sign-in waits produces neither a session nor
/// a challenge, while the unenrolled and enrolled branches do exactly
/// what the issue says.
#[tokio::test]
async fn password_login_rechecks_locked_state() {
    // 1. The checked hash changes WHILE the sign-in waits on the user
    //    lock: the mutation touches another table, so it applies freely;
    //    the recheck after the lock must reject it.
    {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        let pool = db.pool();
        let user = create(pool, None, &new_user("recheck-hash"))
            .await
            .expect("user");
        let mut gate = pool.begin().await.expect("gate");
        sqlx::query("select id from users where id = $1 for update")
            .bind(user.id)
            .execute(&mut *gate)
            .await
            .expect("hold the user lock");
        let login = {
            let (pool, user_id) = (pool.clone(), user.id);
            tokio::spawn(async move {
                let st = token(1);
                begin_password_login(&pool, &session(user_id, &st), HASH, &digest(10), None).await
            })
        };
        wait_for_locks(pool, 1).await;
        sqlx::query("update password_credentials set password_hash = $2 where user_id = $1")
            .bind(user.id)
            .bind(NEW_HASH)
            .execute(pool)
            .await
            .expect("reset the password while the login waits");
        gate.commit().await.expect("release the login");
        let outcome = login.await.expect("login task").expect("begin");
        assert_eq!(
            outcome,
            BeginOutcome::Rejected,
            "the stale hash signs in nothing"
        );
        assert_eq!(session_count(pool, user.id).await, 0);
        assert_eq!(challenge_count(pool, user.id).await, 0);
    }

    // 2. The account is disabled WHILE the sign-in waits: the disable
    //    queues behind the gate ahead of the login, so it commits first
    //    and the recheck under the lock must reject the login.
    {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        let pool = db.pool();
        let user = create(pool, None, &new_user("recheck-disable"))
            .await
            .expect("user");
        let mut gate = pool.begin().await.expect("gate");
        sqlx::query("select id from users where id = $1 for update")
            .bind(user.id)
            .execute(&mut *gate)
            .await
            .expect("hold the user lock");
        let disable = {
            let (pool, user_id) = (pool.clone(), user.id);
            tokio::spawn(async move {
                sqlx::query(
                    "update users set disabled_at = now(), updated_at = now() where id = $1",
                )
                .bind(user_id)
                .execute(&pool)
                .await
            })
        };
        wait_for_locks(pool, 1).await;
        let login = {
            let (pool, user_id) = (pool.clone(), user.id);
            tokio::spawn(async move {
                let st = token(2);
                begin_password_login(&pool, &session(user_id, &st), HASH, &digest(11), None).await
            })
        };
        wait_for_locks(pool, 2).await;
        gate.commit().await.expect("release the queued operations");
        disable.await.expect("disable task").expect("disable");
        let outcome = login.await.expect("login task").expect("begin");
        assert_eq!(
            outcome,
            BeginOutcome::Rejected,
            "a disabled account signs in nothing"
        );
        assert_eq!(session_count(pool, user.id).await, 0);
        assert_eq!(challenge_count(pool, user.id).await, 0);
    }

    // 3. Unenrolled: the login starts a session (replacing the prior one)
    //    and records the last login; no challenge appears.
    {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        let pool = db.pool();
        let user = create(pool, None, &new_user("plain-login"))
            .await
            .expect("user");
        let first = token(3);
        let second = token(4);
        let sess = session(user.id, &first);
        let outcome = begin_password_login(pool, &sess, HASH, &digest(12), None)
            .await
            .expect("begin");
        assert_eq!(outcome, BeginOutcome::SessionStarted);
        assert_eq!(session_count(pool, user.id).await, 1);
        assert!(last_login(pool, "plain-login").await.is_some());
        assert_eq!(challenge_count(pool, user.id).await, 0);
        // The replacement path (#560): the prior session goes.
        let sess = session(user.id, &second);
        let outcome = begin_password_login(pool, &sess, HASH, &digest(13), Some(&first))
            .await
            .expect("begin");
        assert_eq!(outcome, BeginOutcome::SessionStarted);
        assert_eq!(session_count(pool, user.id).await, 1);
        let kept: i64 = sqlx::query_scalar("select count(*) from sessions where token_hash = $1")
            .bind(&second)
            .fetch_one(pool)
            .await
            .expect("count");
        assert_eq!(kept, 1, "the new session is the one that survives");
    }

    // 4. Enrolled: only a challenge — no session, no last-login change —
    //    and a second begin replaces it (one row, new digest, zeroed).
    {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        let pool = db.pool();
        let store = secret_store();
        let user = enrolled_user(pool, &store, "enrolled-login").await;
        let outcome =
            begin_password_login(pool, &session(user.id, &token(5)), HASH, &digest(20), None)
                .await
                .expect("begin");
        assert_eq!(outcome, BeginOutcome::ChallengeRequired);
        assert_eq!(
            session_count(pool, user.id).await,
            0,
            "no session on the branch"
        );
        assert!(last_login(pool, "enrolled-login").await.is_none());
        let (token_hash, failures, expires_at) = challenge_row(pool, user.id).await;
        assert_eq!(
            token_hash,
            digest(20).to_vec(),
            "the digest is what is stored"
        );
        assert_eq!(failures, 0);
        let ttl = (expires_at - OffsetDateTime::now_utc()).whole_seconds();
        assert!((290..=305).contains(&ttl), "TTL is 300 seconds, got {ttl}");
        // The upsert replaces: the old digest carries no authority.
        let outcome =
            begin_password_login(pool, &session(user.id, &token(6)), HASH, &digest(21), None)
                .await
                .expect("begin");
        assert_eq!(outcome, BeginOutcome::ChallengeRequired);
        assert_eq!(
            challenge_count(pool, user.id).await,
            1,
            "still ONE challenge"
        );
        let (token_hash, failures, _) = challenge_row(pool, user.id).await;
        assert_eq!(token_hash, digest(21).to_vec());
        assert_eq!(failures, 0, "failures are zeroed by the replacement");
    }
}

/// CONTRACT 2 — factor redemption is atomic: concurrent reuse of one
/// challenge redeems at most once, and a failure after the factor check
/// (a forced session-insert constraint violation) rolls the whole
/// transaction back — neither factor nor challenge is consumed.
#[tokio::test]
async fn factor_redemption_is_atomic() {
    // 1. OTP race: two concurrent completions of one fresh challenge.
    //    The user lock serialises them; the winner consumes challenge and
    //    factor, the loser rereads a gone challenge and answers stale.
    {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        let pool = db.pool();
        let store = secret_store();
        let user = enrolled_user(pool, &store, "race-otp").await;
        let pending = digest(30);
        let outcome =
            begin_password_login(pool, &session(user.id, &token(31)), HASH, &pending, None)
                .await
                .expect("begin");
        assert_eq!(outcome, BeginOutcome::ChallengeRequired);
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let mut tasks = Vec::new();
        for tag in [40u8, 41] {
            let (pool, store) = (pool.clone(), store.clone());
            let barrier = Arc::clone(&barrier);
            tasks.push(tokio::spawn(async move {
                let tok = token(tag);
                let sess = session(user.id, &tok);
                let verifier = otp_verifier("654321");
                let factor = Factor::Otp("654321");
                barrier.wait().await;
                complete_totp_login(&pool, &store, &sess, &pending, factor, None, verifier).await
            }));
        }
        let mut signed_in = 0;
        let mut stale = 0;
        for task in tasks {
            match task.await.expect("race task").expect("complete") {
                CompleteOutcome::SignedIn(winner) => {
                    signed_in += 1;
                    assert_eq!(winner.id, user.id);
                    assert_eq!(winner.username, "race-otp");
                }
                CompleteOutcome::Stale => stale += 1,
                other => panic!("the loser sees the consumed challenge: {other:?}"),
            }
        }
        assert_eq!(
            (signed_in, stale),
            (1, 1),
            "at most one redemption of one challenge"
        );
        assert_eq!(
            challenge_count(pool, user.id).await,
            0,
            "the challenge went once"
        );
        assert_eq!(session_count(pool, user.id).await, 1);
        let step: i64 = sqlx::query_scalar("select totp_last_used_step from users where id = $1")
            .bind(user.id)
            .fetch_one(pool)
            .await
            .expect("step");
        assert_eq!(step, 1, "the accepted step was persisted once");
        let verified: Option<OffsetDateTime> =
            sqlx::query_scalar("select totp_verified_at from sessions where user_id = $1")
                .bind(user.id)
                .fetch_one(pool)
                .await
                .expect("session");
        assert!(verified.is_some(), "OTP completion stamps totp_verified_at");
    }

    // 2. Recovery race: the same code presented twice — one wins, and a
    //    recovery completion does NOT stamp totp_verified_at.
    {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        let pool = db.pool();
        let store = secret_store();
        let user = enrolled_user(pool, &store, "race-recovery").await;
        let code_hash: [u8; DIGEST_LEN] = [0x77; DIGEST_LEN];
        sqlx::query("insert into totp_recovery_codes (user_id, code_hash) values ($1, $2)")
            .bind(user.id)
            .bind(code_hash)
            .execute(pool)
            .await
            .expect("recovery code");
        let pending = digest(32);
        begin_password_login(pool, &session(user.id, &token(33)), HASH, &pending, None)
            .await
            .expect("begin");
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let mut tasks = Vec::new();
        for tag in [42u8, 43] {
            let (pool, store) = (pool.clone(), store.clone());
            let barrier = Arc::clone(&barrier);
            tasks.push(tokio::spawn(async move {
                let tok = token(tag);
                let sess = session(user.id, &tok);
                let verifier = recovery_verifier(code_hash);
                let factor = Factor::Recovery("ABCD EFGH");
                barrier.wait().await;
                complete_totp_login(&pool, &store, &sess, &pending, factor, None, verifier).await
            }));
        }
        let mut signed_in = 0;
        let mut stale = 0;
        for task in tasks {
            match task.await.expect("race task").expect("complete") {
                CompleteOutcome::SignedIn(_) => signed_in += 1,
                CompleteOutcome::Stale => stale += 1,
                other => panic!("the loser sees the consumed code: {other:?}"),
            }
        }
        assert_eq!((signed_in, stale), (1, 1), "one code, one redemption");
        let remaining: i64 =
            sqlx::query_scalar("select count(*) from totp_recovery_codes where user_id = $1")
                .bind(user.id)
                .fetch_one(pool)
                .await
                .expect("count");
        assert_eq!(remaining, 0, "the matched digest row was deleted once");
        let verified: Option<OffsetDateTime> =
            sqlx::query_scalar("select totp_verified_at from sessions where user_id = $1")
                .bind(user.id)
                .fetch_one(pool)
                .await
                .expect("session");
        assert!(verified.is_none(), "recovery completion does not stamp");
    }

    // 3. Forced session-insert failure: `expires_at` in the past breaks
    //    the sessions check (expires_at > created_at) AFTER the factor was
    //    accepted, so the whole transaction must roll back — challenge,
    //    failures, last-used step and the recovery code all survive.
    {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        let pool = db.pool();
        let store = secret_store();
        let user = enrolled_user(pool, &store, "rollback").await;
        let code_hash: [u8; DIGEST_LEN] = [0x88; DIGEST_LEN];
        sqlx::query("insert into totp_recovery_codes (user_id, code_hash) values ($1, $2)")
            .bind(user.id)
            .bind(code_hash)
            .execute(pool)
            .await
            .expect("recovery code");
        let pending = digest(34);
        begin_password_login(pool, &session(user.id, &token(35)), HASH, &pending, None)
            .await
            .expect("begin");
        let broken = NewSession {
            token_hash: &token(36),
            user_id: user.id,
            source_ip: None,
            user_agent: None,
            expires_at: OffsetDateTime::now_utc() - time::Duration::hours(1),
        };
        let factor = Factor::Otp("654321");
        let verifier = otp_verifier("654321");
        let otp_failure =
            complete_totp_login(pool, &store, &broken, &pending, factor, None, verifier).await;
        assert!(otp_failure.is_err(), "the constraint violation propagates");
        assert_eq!(
            challenge_count(pool, user.id).await,
            1,
            "the challenge survives"
        );
        let (_, failures, _) = challenge_row(pool, user.id).await;
        assert_eq!(failures, 0, "no failure was committed");
        let step: i64 = sqlx::query_scalar("select totp_last_used_step from users where id = $1")
            .bind(user.id)
            .fetch_one(pool)
            .await
            .expect("step");
        assert_eq!(step, 0, "the step update rolled back");
        assert_eq!(session_count(pool, user.id).await, 0);
        // The same for a recovery completion: the matched row is restored.
        let rfactor = Factor::Recovery("code");
        let rverifier = recovery_verifier(code_hash);
        let recovery_failure =
            complete_totp_login(pool, &store, &broken, &pending, rfactor, None, rverifier).await;
        assert!(recovery_failure.is_err());
        let remaining: i64 =
            sqlx::query_scalar("select count(*) from totp_recovery_codes where user_id = $1")
                .bind(user.id)
                .fetch_one(pool)
                .await
                .expect("count");
        assert_eq!(remaining, 1, "the recovery code was not consumed");
        assert_eq!(challenge_count(pool, user.id).await, 1);
        assert_eq!(session_count(pool, user.id).await, 0);
    }
}

/// CONTRACT 3 — the locked challenge lifecycle: expiry after the lock,
/// stale digests after replacement, five committed failures then a
/// throttled answer with the retry duration, and repeatable exact-hash
/// cancellation.
#[tokio::test]
async fn locked_challenge_lifecycle() {
    // 1. Expiry is evaluated AFTER waiting for the lock: the challenge
    //    expires while the completion is blocked, and the answer is stale.
    {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        let pool = db.pool();
        let store = secret_store();
        let user = enrolled_user(pool, &store, "expiry").await;
        let pending = digest(50);
        seed_challenge(pool, user.id, &pending, 1).await;
        let mut gate = pool.begin().await.expect("gate");
        sqlx::query("select id from users where id = $1 for update")
            .bind(user.id)
            .execute(&mut *gate)
            .await
            .expect("hold the user lock");
        let complete = {
            let (pool, store) = (pool.clone(), store.clone());
            tokio::spawn(async move {
                let tok = token(51);
                let sess = session(user.id, &tok);
                let verifier = otp_verifier("111111");
                let factor = Factor::Otp("111111");
                complete_totp_login(&pool, &store, &sess, &pending, factor, None, verifier).await
            })
        };
        wait_for_locks(pool, 1).await;
        tokio::time::sleep(Duration::from_millis(1600)).await;
        gate.commit().await.expect("release the completion");
        let outcome = complete.await.expect("task").expect("complete");
        assert!(
            matches!(outcome, CompleteOutcome::Stale),
            "an expired challenge is stale: {outcome:?}"
        );
        assert_eq!(
            challenge_count(pool, user.id).await,
            1,
            "nothing consumed it"
        );
    }

    // 2. A replacement upsert retires the old digest; the new one works.
    {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        let pool = db.pool();
        let store = secret_store();
        let user = enrolled_user(pool, &store, "replaced").await;
        begin_password_login(pool, &session(user.id, &token(60)), HASH, &digest(60), None)
            .await
            .expect("first begin");
        begin_password_login(pool, &session(user.id, &token(61)), HASH, &digest(61), None)
            .await
            .expect("second begin");
        let factor = Factor::Otp("654321");
        let verifier = otp_verifier("654321");
        let tok = token(62);
        let sess = session(user.id, &tok);
        let old = complete_totp_login(pool, &store, &sess, &digest(60), factor, None, &verifier)
            .await
            .expect("complete");
        assert!(
            matches!(old, CompleteOutcome::Stale),
            "the replaced challenge cannot complete: {old:?}"
        );
        let tok = token(63);
        let sess = session(user.id, &tok);
        let fresh = complete_totp_login(pool, &store, &sess, &digest(61), factor, None, &verifier)
            .await
            .expect("complete");
        assert!(
            matches!(fresh, CompleteOutcome::SignedIn(_)),
            "the current digest completes: {fresh:?}"
        );
        assert_eq!(
            challenge_count(pool, user.id).await,
            0,
            "the challenge was consumed"
        );
        assert_eq!(session_count(pool, user.id).await, 1);
    }

    // 3. Five failed submissions commit (failures 1..=5); the sixth is
    //    throttled with the remaining retry duration until expiry, and
    //    persists nothing.
    {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        let pool = db.pool();
        let store = secret_store();
        let user = enrolled_user(pool, &store, "throttle").await;
        let pending = digest(70);
        begin_password_login(pool, &session(user.id, &token(71)), HASH, &pending, None)
            .await
            .expect("begin");
        let factor = Factor::Otp("000000");
        let verifier = reject_verifier();
        let tok = token(72);
        let sess = session(user.id, &tok);
        for expected in 1..=5i16 {
            let outcome =
                complete_totp_login(pool, &store, &sess, &pending, factor, None, &verifier)
                    .await
                    .expect("complete");
            assert!(
                matches!(outcome, CompleteOutcome::Invalid),
                "attempt {expected} is invalid"
            );
            let (_, failures, _) = challenge_row(pool, user.id).await;
            assert_eq!(failures, expected, "the failure committed");
        }
        let tok = token(73);
        let sess = session(user.id, &tok);
        let CompleteOutcome::Throttled { retry_after } =
            complete_totp_login(pool, &store, &sess, &pending, factor, None, &verifier)
                .await
                .expect("complete")
        else {
            panic!("the limit throttles");
        };
        assert!(
            retry_after > time::Duration::ZERO && retry_after <= time::Duration::seconds(300),
            "the retry duration runs until expiry: {retry_after:?}"
        );
        let (_, failures, _) = challenge_row(pool, user.id).await;
        assert_eq!(failures, 5, "the throttled attempt persists nothing");
        assert_eq!(session_count(pool, user.id).await, 0);
        // A seventh attempt is still throttled.
        let tok = token(74);
        let sess = session(user.id, &tok);
        assert!(matches!(
            complete_totp_login(pool, &store, &sess, &pending, factor, None, &verifier)
                .await
                .expect("complete"),
            CompleteOutcome::Throttled { .. }
        ));
    }

    // 4. Cancellation deletes only the exact digest and is repeatable.
    {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        let pool = db.pool();
        let store = secret_store();
        // Two users: one challenge per user, so each keeps its own digest.
        let user = enrolled_user(pool, &store, "cancel").await;
        let other = enrolled_user(pool, &store, "cancel-other").await;
        begin_password_login(pool, &session(user.id, &token(80)), HASH, &digest(80), None)
            .await
            .expect("begin");
        let tok = token(81);
        let sess = session(other.id, &tok);
        begin_password_login(pool, &sess, HASH, &digest(81), None)
            .await
            .expect("begin");
        cancel_totp_login(pool, &digest(80))
            .await
            .expect("first cancel");
        cancel_totp_login(pool, &digest(80))
            .await
            .expect("a second cancel is a no-op success");
        cancel_totp_login(pool, &digest(99))
            .await
            .expect("an absent digest is a no-op success");
        let factor = Factor::Otp("654321");
        let verifier = otp_verifier("654321");
        let tok = token(82);
        let sess = session(user.id, &tok);
        let stale = complete_totp_login(pool, &store, &sess, &digest(80), factor, None, &verifier)
            .await
            .expect("complete");
        assert!(
            matches!(stale, CompleteOutcome::Stale),
            "the cancelled digest cannot complete: {stale:?}"
        );
        let tok = token(83);
        let sess = session(other.id, &tok);
        let signed_in =
            complete_totp_login(pool, &store, &sess, &digest(81), factor, None, &verifier)
                .await
                .expect("complete");
        assert!(
            matches!(signed_in, CompleteOutcome::SignedIn(_)),
            "the other digest was untouched: {signed_in:?}"
        );
    }
}

/// CONTRACT 4 — the two failure fall-throughs of #617: replay guard and recovery mismatch.
#[tokio::test]
async fn fallthroughs_commit_only_failures() {
    let Some((_test, db)) = fresh().await else {
        return;
    };
    let pool = db.pool();
    let store = secret_store();
    let user = enrolled_user(pool, &store, "replay").await;
    sqlx::query("update users set totp_last_used_step = 7 where id = $1")
        .bind(user.id)
        .execute(pool)
        .await
        .expect("saved step");
    let pending = digest(90);
    seed_challenge(pool, user.id, &pending, 300).await;
    sqlx::query("insert into totp_recovery_codes (user_id, code_hash) values ($1, $2)")
        .bind(user.id)
        .bind([0x99u8; DIGEST_LEN])
        .execute(pool)
        .await
        .expect("recovery code");
    let tok = token(92);
    let sess = session(user.id, &tok);
    let v = |a: &Attempt<'_>| Verdict::OtpStep(a.saved_step);
    let f = Factor::Otp("654321");
    let res = complete_totp_login(pool, &store, &sess, &pending, f, None, v).await;
    let out = res.expect("complete");
    assert!(matches!(out, CompleteOutcome::Invalid), "replay: {out:?}");
    assert_eq!(challenge_row(pool, user.id).await.1, 1, "failure committed");
    assert_eq!(session_count(pool, user.id).await, 0, "no session");
    let step: i64 = sqlx::query_scalar("select totp_last_used_step from users where id = $1")
        .bind(user.id)
        .fetch_one(pool)
        .await
        .expect("step");
    assert_eq!(step, 7, "the saved step did not advance");
    let rv = recovery_verifier([0xAA; DIGEST_LEN]);
    let g = Factor::Recovery("code");
    let res = complete_totp_login(pool, &store, &sess, &pending, g, None, rv).await;
    let out = res.expect("complete");
    assert!(matches!(out, CompleteOutcome::Invalid), "mismatch: {out:?}");
    assert_eq!(challenge_row(pool, user.id).await.1, 2, "second failure");
    assert_eq!(session_count(pool, user.id).await, 0, "no session");
    let left: i64 = sqlx::query_scalar("select count(*) from totp_recovery_codes")
        .fetch_one(pool)
        .await
        .expect("count");
    assert_eq!(left, 1, "the present digest was not consumed");
}
