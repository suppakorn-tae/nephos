//! Tests for #589 (AUTH-05, AUTH-06): ending credentials — self-service
//! password change, administrator password reset and account disable —
//! deletes the pending TOTP enrolment and login challenge and their seed,
//! while the active factor survives a reset and the #560 session/token
//! revocation behaviour is unchanged.

use super::*;
use crate::users::{NewUser, UserChange, create, create_session, get, session_user, update};
use crate::{Database, TestDatabase};
use sqlx::PgPool;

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

fn token(tag: u8) -> Vec<u8> {
    vec![tag; TOKEN_HASH_LEN]
}

/// The pending and active TOTP rows seeded for one user; the pending and
/// active seeds are deliberately different `secrets` rows.
struct PendingAndActive {
    active_seed: Uuid,
    pending_seed: Uuid,
    enrolment_cookie: Vec<u8>,
    challenge_cookie: Vec<u8>,
    recovery_code: Vec<u8>,
    last_step: i64,
}

/// Seeds pending AND active TOTP state directly with SQL: two secret rows,
/// `users.totp_secret_id` + `totp_last_used_step` on the active one, a
/// `totp_enrolments` row holding the pending session hash and the pending
/// seed, a `totp_login_challenges` row and one recovery code.
async fn seed_pending_and_active(pool: &PgPool, user_id: Uuid, tag: u8) -> PendingAndActive {
    let active_seed = insert_secret(pool, tag).await;
    let pending_seed = insert_secret(pool, tag.wrapping_add(100)).await;
    let fixture = PendingAndActive {
        active_seed,
        pending_seed,
        enrolment_cookie: token(tag.wrapping_add(10)),
        challenge_cookie: token(tag.wrapping_add(20)),
        recovery_code: token(tag.wrapping_add(30)),
        last_step: 7,
    };
    sqlx::query("update users set totp_secret_id = $2, totp_last_used_step = $3 where id = $1")
        .bind(user_id)
        .bind(fixture.active_seed)
        .bind(fixture.last_step)
        .execute(pool)
        .await
        .expect("active seed");
    sqlx::query(
        "insert into totp_enrolments (user_id, session_hash, secret_id, expires_at) \
         values ($1, $2, $3, now() + interval '10 minutes')",
    )
    .bind(user_id)
    .bind(&fixture.enrolment_cookie)
    .bind(fixture.pending_seed)
    .execute(pool)
    .await
    .expect("pending enrolment");
    sqlx::query(
        "insert into totp_login_challenges (user_id, token_hash, expires_at) \
         values ($1, $2, now() + interval '5 minutes')",
    )
    .bind(user_id)
    .bind(&fixture.challenge_cookie)
    .execute(pool)
    .await
    .expect("login challenge");
    sqlx::query("insert into totp_recovery_codes (user_id, code_hash) values ($1, $2)")
        .bind(user_id)
        .bind(&fixture.recovery_code)
        .execute(pool)
        .await
        .expect("recovery code");
    fixture
}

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

async fn count(pool: &PgPool, sql: &'static str, bind: Uuid) -> i64 {
    sqlx::query_scalar(sql)
        .bind(bind)
        .fetch_one(pool)
        .await
        .expect("count")
}

/// The pending enrolment, login challenge and their seed must all be gone.
async fn assert_pending_gone(pool: &PgPool, user_id: Uuid, fixture: &PendingAndActive) {
    assert_eq!(
        count(
            pool,
            "select count(*) from totp_enrolments where user_id = $1",
            user_id
        )
        .await,
        0,
        "the pending enrolment is deleted"
    );
    assert_eq!(
        count(
            pool,
            "select count(*) from totp_login_challenges where user_id = $1",
            user_id
        )
        .await,
        0,
        "the pending login challenge is deleted"
    );
    assert_eq!(
        count(
            pool,
            "select count(*) from secrets where id = $1",
            fixture.pending_seed
        )
        .await,
        0,
        "the pending seed is deleted"
    );
}

/// The active factor must survive: `users.totp_secret_id` and
/// `totp_last_used_step` still point at the original active seed and the
/// recovery codes are untouched.
async fn assert_active_intact(pool: &PgPool, user_id: Uuid, fixture: &PendingAndActive) {
    let (secret, step): (Option<Uuid>, Option<i64>) =
        sqlx::query_as("select totp_secret_id, totp_last_used_step from users where id = $1")
            .bind(user_id)
            .fetch_one(pool)
            .await
            .expect("user row");
    assert_eq!(
        secret,
        Some(fixture.active_seed),
        "the active seed survives"
    );
    assert_eq!(step, Some(fixture.last_step), "the last-used step survives");
    assert_eq!(
        count(
            pool,
            "select count(*) from totp_recovery_codes where user_id = $1",
            user_id
        )
        .await,
        1,
        "the recovery codes survive"
    );
}

async fn unrevoked_tokens(pool: &PgPool, user_id: Uuid) -> i64 {
    sqlx::query_scalar("select count(*) from api_tokens where user_id = $1 and revoked_at is null")
        .bind(user_id)
        .fetch_one(pool)
        .await
        .expect("token count")
}

#[tokio::test]
async fn credential_changes_invalidate_pending() {
    let Some((_test, db)) = fresh().await else {
        return;
    };
    let pool = db.pool();

    // 1. Self-service password change: the changing session survives, every
    //    other session and token ends, and the pending TOTP state dies.
    let self_change = create(pool, None, &new_user("self-change"))
        .await
        .expect("user");
    let keep = token(1);
    let other = token(2);
    seed_session(pool, self_change.id, &keep).await;
    seed_session(pool, self_change.id, &other).await;
    create_api_token(pool, self_change.id, &keep, "script", &token(40), 30)
        .await
        .expect("token")
        .expect("token inserted");
    let fixture = seed_pending_and_active(pool, self_change.id, 1).await;

    set_password_and_end_credentials(pool, self_change.id, NEW_HASH, &keep)
        .await
        .expect("self-service change");

    assert_pending_gone(pool, self_change.id, &fixture).await;
    assert_active_intact(pool, self_change.id, &fixture).await;
    assert!(
        session_user(pool, &keep).await.expect("lookup").is_some(),
        "the changing session survives a self-service change"
    );
    assert!(
        session_user(pool, &other).await.expect("lookup").is_none(),
        "the other session is revoked"
    );
    assert_eq!(unrevoked_tokens(pool, self_change.id).await, 0);

    // 2. Administrator password reset: every session and token ends, the
    //    pending TOTP state dies, and the active factor is preserved.
    let admin_reset = create(pool, None, &new_user("admin-reset"))
        .await
        .expect("user");
    let first = token(3);
    let second = token(4);
    seed_session(pool, admin_reset.id, &first).await;
    seed_session(pool, admin_reset.id, &second).await;
    create_api_token(pool, admin_reset.id, &first, "script", &token(41), 30)
        .await
        .expect("token")
        .expect("token inserted");
    let fixture = seed_pending_and_active(pool, admin_reset.id, 50).await;

    set_password(pool, admin_reset.id, NEW_HASH, true)
        .await
        .expect("administrator reset");

    assert_pending_gone(pool, admin_reset.id, &fixture).await;
    assert_active_intact(pool, admin_reset.id, &fixture).await;
    assert!(
        session_user(pool, &first).await.expect("lookup").is_none(),
        "a reset revokes every session"
    );
    assert!(session_user(pool, &second).await.expect("lookup").is_none());
    assert_eq!(unrevoked_tokens(pool, admin_reset.id).await, 0);

    // 3. Disable deletes the pending state for good; re-enabling must not
    //    resurrect it, and the active factor stays untouched throughout.
    let disabled = create(pool, None, &new_user("disable"))
        .await
        .expect("user");
    let session = token(5);
    seed_session(pool, disabled.id, &session).await;
    create_api_token(pool, disabled.id, &session, "script", &token(42), 30)
        .await
        .expect("token")
        .expect("token inserted");
    let fixture = seed_pending_and_active(pool, disabled.id, 100).await;

    let mut change = UserChange {
        first_name: disabled.first_name.clone(),
        last_name: disabled.last_name.clone(),
        email: None,
        is_admin: false,
        disabled: true,
    };
    update(pool, disabled.id, &change).await.expect("disable");

    assert_pending_gone(pool, disabled.id, &fixture).await;
    assert_active_intact(pool, disabled.id, &fixture).await;
    assert!(
        session_user(pool, &session)
            .await
            .expect("lookup")
            .is_none(),
        "disabling ends the sessions"
    );
    assert_eq!(unrevoked_tokens(pool, disabled.id).await, 0);

    change.disabled = false;
    let reenabled = update(pool, disabled.id, &change).await.expect("re-enable");
    assert!(!reenabled.disabled);
    assert_pending_gone(pool, disabled.id, &fixture).await;
    assert_active_intact(pool, disabled.id, &fixture).await;
    assert_eq!(get(pool, disabled.id).await.expect("get").id, disabled.id);
}
