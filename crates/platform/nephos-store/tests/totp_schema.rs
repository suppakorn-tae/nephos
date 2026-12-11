//! Schema tests for local TOTP (#586, migration 0017): the 0016 -> 0017
//! upgrade keeps every existing local and OIDC credential working, and the
//! new tables and constraints reject every inconsistent TOTP state.

use nephos_store::identity_providers;
use nephos_store::users;
use nephos_store::{Database, TestDatabase};
use sqlx::postgres::{PgPool, PgPoolOptions};
use uuid::Uuid;

/// The repository-root migrations directory (this crate sits three levels
/// down, the same path the embedded migrator in `lib.rs` uses).
const MIGRATIONS_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../../migrations");

/// The fake argon2id PHC string the store's unit tests use; the schema only
/// checks the `$argon2id$` prefix.
const PASSWORD_HASH: &str = "$argon2id$v=19$m=19456,t=2,p=1$c29tZXNhbHRzb21lc2FsdA$\
                            9pXZ0m9K2q3r3H0hH1n2cQ3v0kZ1n3o5Q7s9u1w3y5A8";

/// Runs `query` and asserts the schema refuses it with a database error
/// (a constraint violation), not a connection or syntax problem.
macro_rules! assert_rejected {
    ($pool:expr, $query:expr) => {
        let error = $query
            .execute($pool)
            .await
            .expect_err("the schema must reject this");
        assert!(
            matches!(error, sqlx::Error::Database(_)),
            "expected a constraint error, got {error:?}"
        );
    };
}

/// A fresh database with every migration (0001..0017) applied, or `None`
/// when no test Postgres is reachable (the harness prints why).
async fn migrated() -> Option<(TestDatabase, Database)> {
    let test = TestDatabase::new().await.ok()?;
    let db = Database::connect(test.url())
        .await
        .expect("connect and migrate");
    Some((test, db))
}

/// One row of the encrypted `secrets` table, as the schema requires it.
async fn new_secret(pool: &PgPool, purpose: &str) -> Uuid {
    sqlx::query_scalar(
        "insert into secrets (purpose, key_id, nonce, ciphertext) \
         values ($1, 'test-key', $2, $3) returning id",
    )
    .bind(purpose)
    .bind(vec![7u8; 24])
    .bind(vec![1u8, 2, 3, 4])
    .fetch_one(pool)
    .await
    .expect("insert secret")
}

async fn count(pool: &PgPool, sql: &'static str) -> i64 {
    sqlx::query_as::<_, (i64,)>(sql)
        .fetch_one(pool)
        .await
        .expect("count query")
        .0
}

/// Upgrades a database seeded at 0016 (local AND OIDC users, live sessions,
/// an API token) to 0017 and proves nothing was lost and nothing new was
/// invented (AUTH-05, NFR-02).
#[tokio::test]
async fn migration_preserves_legacy_accounts() {
    let Ok(test) = TestDatabase::new().await else {
        eprintln!("nephos-store: no test Postgres (set NEPHOS_TEST_ADMIN_URL); skipping");
        return;
    };
    // A plain pool, not `Database::connect`: that would run every embedded
    // migration, and this test needs the database to stop at 0016 first.
    let pool = PgPoolOptions::new()
        .max_connections(2)
        .connect(test.url())
        .await
        .expect("connect to the fresh database");
    let mut conn = pool.acquire().await.expect("connection");

    // Bring the database to 0016, the schema main had before #586.
    let mut paths: Vec<_> = std::fs::read_dir(MIGRATIONS_DIR)
        .expect("migrations directory")
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "sql"))
        .collect();
    paths.sort();
    let mut applied = 0;
    for path in paths {
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .expect("utf-8 migration file name");
        let version: u32 = name[..4].parse().expect("migration number prefix");
        if version >= 17 {
            break;
        }
        let sql = std::fs::read_to_string(&path).expect("read migration");
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
            .execute(&mut *conn)
            .await
            .unwrap_or_else(|error| panic!("{name} failed: {error}"));
        applied += 1;
    }
    assert_eq!(applied, 16, "0001..0016 applied before seeding");

    // Seed the legacy state: a local user with a password, an OIDC-only
    // user, one live session each and an API token for the local user.
    let provider_secret = new_secret(&pool, "oidc").await;
    let provider: Uuid = sqlx::query_scalar(
        "insert into identity_providers (name, issuer_url, client_id, client_secret_id) \
         values ('test-oidc', 'https://id.example.com', 'nephos', $1) returning id",
    )
    .bind(provider_secret)
    .fetch_one(&pool)
    .await
    .expect("insert provider");
    let local: Uuid = sqlx::query_scalar(
        "insert into users (username, first_name, last_name) \
         values ('local', 'Loc', 'Al') returning id",
    )
    .fetch_one(&pool)
    .await
    .expect("insert local user");
    sqlx::query("insert into password_credentials (user_id, password_hash) values ($1, $2)")
        .bind(local)
        .bind(PASSWORD_HASH)
        .execute(&pool)
        .await
        .expect("insert password credential");
    let oidc: Uuid = sqlx::query_scalar(
        "insert into users (username, first_name, last_name) \
         values ('oidc-user', 'Oid', 'Cee') returning id",
    )
    .fetch_one(&pool)
    .await
    .expect("insert oidc user");
    let identity: Uuid = sqlx::query_scalar(
        "insert into user_identities (user_id, provider_id, subject) \
         values ($1, $2, 'subject-1') returning id",
    )
    .bind(oidc)
    .bind(provider)
    .fetch_one(&pool)
    .await
    .expect("insert identity");
    let session_token = vec![1u8; 32];
    sqlx::query(
        "insert into sessions (token_hash, user_id, method, expires_at) \
         values ($1, $2, 'password', now() + interval '1 hour')",
    )
    .bind(&session_token)
    .bind(local)
    .execute(&pool)
    .await
    .expect("insert session");
    let oidc_session_token = vec![2u8; 32];
    sqlx::query(
        "insert into sessions (token_hash, user_id, method, identity_id, expires_at) \
         values ($1, $2, 'oidc', $3, now() + interval '1 hour')",
    )
    .bind(&oidc_session_token)
    .bind(oidc)
    .bind(identity)
    .execute(&pool)
    .await
    .expect("insert oidc session");
    let api_token_hash = vec![3u8; 32];
    sqlx::query(
        "insert into api_tokens (user_id, name, token_hash, expires_at) \
         values ($1, 'ci', $2, now() + interval '1 day')",
    )
    .bind(local)
    .bind(&api_token_hash)
    .execute(&pool)
    .await
    .expect("insert api token");

    // Apply the new migration on top of the seeded legacy state.
    let path = format!("{MIGRATIONS_DIR}/0017_local_totp.sql");
    let sql = std::fs::read_to_string(&path).expect("read 0017");
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
        .execute(&mut *conn)
        .await
        .expect("apply 0017");
    drop(conn);

    // The original credential lookups still work.
    let local_user = users::find_by_username(&pool, "local")
        .await
        .expect("find local")
        .expect("the local user survives the upgrade");
    assert!(local_user.has_password);
    let credential = users::password_credential(&pool, local)
        .await
        .expect("password credential")
        .expect("the local password survives");
    assert_eq!(credential.hash, PASSWORD_HASH);
    let oidc_user = users::find_by_username(&pool, "oidc-user")
        .await
        .expect("find oidc")
        .expect("the oidc user survives the upgrade");
    assert!(!oidc_user.has_password);
    assert!(
        users::password_credential(&pool, oidc)
            .await
            .expect("oidc credential lookup")
            .is_none(),
        "an oidc-only user still has no password row"
    );
    let linked =
        identity_providers::find_identity_by_provider_subject(&pool, provider, "subject-1")
            .await
            .expect("identity lookup")
            .expect("the oidc identity survives");
    assert_eq!(linked.user_id, oidc);
    let session_owner = users::session_user(&pool, &session_token)
        .await
        .expect("session lookup")
        .expect("the password session survives");
    assert_eq!(session_owner.id, local);
    let oidc_session_owner = users::session_user(&pool, &oidc_session_token)
        .await
        .expect("oidc session lookup")
        .expect("the oidc session survives");
    assert_eq!(oidc_session_owner.id, oidc);
    let (_, token_owner) = users::api_token_user(&pool, &api_token_hash)
        .await
        .expect("api token lookup")
        .expect("the api token survives");
    assert_eq!(token_owner.id, local);

    // The new state is empty / NULL for every existing row.
    assert_eq!(
        count(&pool, "select count(*) from totp_enrolments").await,
        0
    );
    assert_eq!(
        count(&pool, "select count(*) from totp_login_challenges").await,
        0
    );
    assert_eq!(
        count(&pool, "select count(*) from totp_recovery_codes").await,
        0
    );
    assert_eq!(
        count(
            &pool,
            "select count(*) from users \
             where totp_secret_id is not null or totp_last_used_step is not null"
        )
        .await,
        0
    );
    assert_eq!(
        count(
            &pool,
            "select count(*) from sessions where totp_verified_at is not null"
        )
        .await,
        0
    );
}

/// The 0017 constraints refuse every inconsistent TOTP state and accept the
/// consistent ones (AUTH-05, NFR-02).
#[tokio::test]
async fn totp_constraints() {
    let Some((_test, db)) = migrated().await else {
        eprintln!("nephos-store: no test Postgres (set NEPHOS_TEST_ADMIN_URL); skipping");
        return;
    };
    let pool = db.pool();
    let user: Uuid = sqlx::query_scalar(
        "insert into users (username, first_name, last_name) \
         values ('tae', 'Tae', 'K') returning id",
    )
    .fetch_one(pool)
    .await
    .expect("insert user");
    let other: Uuid = sqlx::query_scalar(
        "insert into users (username, first_name, last_name) \
         values ('other', 'Oth', 'Er') returning id",
    )
    .fetch_one(pool)
    .await
    .expect("insert other user");

    // Active seed: a secret a user relies on cannot be deleted.
    let active = new_secret(pool, "totp").await;
    sqlx::query("update users set totp_secret_id = $1, totp_last_used_step = 0 where id = $2")
        .bind(active)
        .bind(user)
        .execute(pool)
        .await
        .expect("activate totp");
    assert_rejected!(
        pool,
        sqlx::query("delete from secrets where id = $1").bind(active)
    );

    // Pending seed: the enrolment's secret cannot be deleted either.
    let pending = new_secret(pool, "totp").await;
    sqlx::query(
        "insert into totp_enrolments (user_id, session_hash, secret_id, expires_at) \
         values ($1, $2, $3, now() + interval '15 minutes')",
    )
    .bind(user)
    .bind(vec![4u8; 32])
    .bind(pending)
    .execute(pool)
    .await
    .expect("insert enrolment");
    assert_rejected!(
        pool,
        sqlx::query("delete from secrets where id = $1").bind(pending)
    );
    // Control: an unreferenced secret is still deletable.
    let spare = new_secret(pool, "totp").await;
    sqlx::query("delete from secrets where id = $1")
        .bind(spare)
        .execute(pool)
        .await
        .expect("an unreferenced secret deletes");

    // `totp_last_used_step`: non-negative, and it pairs with the secret.
    assert_rejected!(
        pool,
        sqlx::query("update users set totp_last_used_step = -1 where id = $1").bind(user)
    );
    assert_rejected!(
        pool,
        sqlx::query("update users set totp_last_used_step = null where id = $1").bind(user)
    );
    assert_rejected!(
        pool,
        sqlx::query("update users set totp_secret_id = null where id = $1").bind(user)
    );

    // The method check: only password sessions may carry `totp_verified_at`.
    let provider_secret = new_secret(pool, "oidc").await;
    let provider: Uuid = sqlx::query_scalar(
        "insert into identity_providers (name, issuer_url, client_id, client_secret_id) \
         values ('test-oidc', 'https://id.example.com', 'nephos', $1) returning id",
    )
    .bind(provider_secret)
    .fetch_one(pool)
    .await
    .expect("insert provider");
    let identity: Uuid = sqlx::query_scalar(
        "insert into user_identities (user_id, provider_id, subject) \
         values ($1, $2, 'subject-1') returning id",
    )
    .bind(user)
    .bind(provider)
    .fetch_one(pool)
    .await
    .expect("insert identity");
    assert_rejected!(
        pool,
        sqlx::query(
            "insert into sessions \
             (token_hash, user_id, method, identity_id, expires_at, totp_verified_at) \
             values ($1, $2, 'oidc', $3, now() + interval '1 hour', now())"
        )
        .bind(vec![5u8; 32])
        .bind(user)
        .bind(identity)
    );
    // Controls: an oidc session without TOTP, and a password session with it.
    sqlx::query(
        "insert into sessions (token_hash, user_id, method, identity_id, expires_at) \
         values ($1, $2, 'oidc', $3, now() + interval '1 hour')",
    )
    .bind(vec![6u8; 32])
    .bind(user)
    .bind(identity)
    .execute(pool)
    .await
    .expect("oidc session without totp");
    sqlx::query(
        "insert into sessions \
         (token_hash, user_id, method, expires_at, totp_verified_at) \
         values ($1, $2, 'password', now() + interval '1 hour', now())",
    )
    .bind(vec![8u8; 32])
    .bind(user)
    .execute(pool)
    .await
    .expect("password session with totp");

    // Short hashes: every hash column is exactly 32 bytes.
    assert_rejected!(
        pool,
        sqlx::query(
            "insert into totp_enrolments (user_id, session_hash, secret_id, expires_at) \
             values ($1, $2, $3, now() + interval '15 minutes')"
        )
        .bind(other)
        .bind(vec![9u8; 31])
        .bind(new_secret(pool, "totp").await)
    );
    assert_rejected!(
        pool,
        sqlx::query(
            "insert into totp_login_challenges (user_id, token_hash, expires_at) \
             values ($1, $2, now() + interval '5 minutes')"
        )
        .bind(user)
        .bind(vec![10u8; 33])
    );
    assert_rejected!(
        pool,
        sqlx::query("insert into totp_recovery_codes (user_id, code_hash) values ($1, $2)")
            .bind(user)
            .bind(vec![11u8; 31])
    );

    // Failure counts above five are refused; five itself is allowed.
    assert_rejected!(
        pool,
        sqlx::query(
            "insert into totp_enrolments \
             (user_id, session_hash, secret_id, expires_at, failures) \
             values ($1, $2, $3, now() + interval '15 minutes', 6)"
        )
        .bind(other)
        .bind(vec![12u8; 32])
        .bind(new_secret(pool, "totp").await)
    );
    assert_rejected!(
        pool,
        sqlx::query(
            "insert into totp_login_challenges \
             (user_id, token_hash, expires_at, failures) \
             values ($1, $2, now() + interval '5 minutes', 6)"
        )
        .bind(user)
        .bind(vec![13u8; 32])
    );
    sqlx::query(
        "insert into totp_login_challenges \
         (user_id, token_hash, expires_at, failures) \
         values ($1, $2, now() + interval '5 minutes', 5)",
    )
    .bind(user)
    .bind(vec![14u8; 32])
    .execute(pool)
    .await
    .expect("five failures is still allowed");
    sqlx::query("insert into totp_recovery_codes (user_id, code_hash) values ($1, $2)")
        .bind(user)
        .bind(vec![15u8; 32])
        .execute(pool)
        .await
        .expect("recovery code inserts");
}
