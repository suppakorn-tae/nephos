//! People, their local password and their browser sessions (AUTH-01, AUTH-04,
//! AUTH-07, EP-08).
//!
//! Three tables of the identity section of the schema are served here:
//!
//! | Table | What it holds |
//! |---|---|
//! | `users` | one row per person: a UUIDv7 id, a unique lower-case username, names, the admin flag and the disabled timestamp |
//! | `password_credentials` | the argon2id PHC string for local password login, separate from `users` so an OIDC-only user has no row (AUTH-01) |
//! | `sessions` | browser sessions; only the SHA-256 of the random 256-bit cookie token is stored (EP-08) |
//!
//! # Passwords
//!
//! Nothing in this module hashes or checks a password: it stores and returns
//! the PHC string, and the API layer (`nephos-api`) is the only place that
//! runs argon2. That keeps the hashing cost and the constant-time comparison
//! next to the request that needs them, and keeps the database crate free of
//! password policy.
//!
//! # Sessions
//!
//! A session row is keyed by the SHA-256 of the cookie value, never by the
//! value itself, so a database dump does not hand out live sessions.
//! [`session_user`] returns nothing for an expired session or a disabled
//! user, so disabling a user ends their sessions even before the rows are
//! deleted; [`update`] deletes them as well.
//!
//! # The last admin
//!
//! AUTH-04: at least one admin login always stays available. [`update`]
//! refuses to disable or demote the last enabled admin, and it serialises
//! admin changes with a transaction-scoped advisory lock so two concurrent
//! requests cannot both see "another admin exists" and both succeed.

use std::net::IpAddr;

use sqlx::PgPool;
use time::OffsetDateTime;
use uuid::Uuid;

use thiserror::Error;

/// Theme preference. Mirrors the `theme_mode` enum.
#[derive(
    Clone,
    Copy,
    PartialEq,
    Eq,
    Debug,
    sqlx::Type,
    utoipa::ToSchema,
    serde::Serialize,
    serde::Deserialize,
)]
#[sqlx(type_name = "theme_mode", rename_all = "lowercase")]
#[serde(rename_all = "lowercase")]
pub enum ThemeMode {
    /// Follow the operating system / browser preference.
    System,
    /// Always use the light theme.
    Light,
    /// Always use the dark theme.
    Dark,
}

/// A person, as the API and the dashboard see them.
///
/// `has_password` and `must_change` come from `password_credentials`; an
/// OIDC-only user has both `false`.
#[derive(Clone, Debug, PartialEq, Eq, sqlx::FromRow)]
pub struct User {
    /// Permanent id (UUIDv7, AD-09). Never changes (AUTH-07).
    pub id: Uuid,
    /// Unique, lower-case, renameable (AUTH-07).
    pub username: String,
    /// First name.
    pub first_name: String,
    /// Last name.
    pub last_name: String,
    /// Contact address only; never used to link a login (AUTH-07).
    pub email: Option<String>,
    /// Whether the user is an administrator (ACC-02).
    pub is_admin: bool,
    /// IANA time zone name (e.g. "Asia/Bangkok"). NULL = NEPHOS_DEFAULT_TZ (UX-09).
    pub timezone: Option<String>,
    /// Theme preference: system, light, or dark (UX-07).
    pub theme: ThemeMode,
    /// Set when the account may not sign in any more.
    pub disabled: bool,
    /// Last successful sign-in, in UTC.
    pub last_login_at: Option<OffsetDateTime>,
    /// When the account was created, in UTC.
    pub created_at: OffsetDateTime,
    /// Whether a local password exists.
    pub has_password: bool,
    /// Whether an admin reset the password and the user must change it.
    pub must_change: bool,
}

/// The fields an admin sets when creating a user.
#[derive(Clone, Debug)]
pub struct NewUser {
    /// The username; validated by [`valid_username`] before it reaches SQL.
    pub username: String,
    /// First name.
    pub first_name: String,
    /// Last name.
    pub last_name: String,
    /// Contact address, if any.
    pub email: Option<String>,
    /// Whether the user is an administrator.
    pub is_admin: bool,
    /// The argon2id PHC string for a local password, if the user gets one.
    pub password_hash: Option<String>,
    /// Whether the user must change that password at next sign-in.
    pub must_change: bool,
}

/// The complete desired state of a user after an admin edit.
///
/// A partial update is the caller's job: read the [`User`], change what the
/// request asked for, and pass the whole state here, so one row is written
/// once and the last-admin check sees the final values.
#[derive(Clone, Debug)]
pub struct UserChange {
    /// First name.
    pub first_name: String,
    /// Last name.
    pub last_name: String,
    /// Contact address; `None` clears it.
    pub email: Option<String>,
    /// Whether the user is an administrator.
    pub is_admin: bool,
    /// Whether the account is disabled.
    pub disabled: bool,
}

/// Preferences a user can change themselves (AUTH-07, UX-07, UX-09).
#[derive(Clone, Debug)]
pub struct UserPreferences {
    /// First name.
    pub first_name: String,
    /// Last name.
    pub last_name: String,
    /// IANA time zone name (e.g. "Asia/Bangkok"); `None` clears to default.
    pub timezone: Option<String>,
    /// Theme preference: system, light, or dark.
    pub theme: ThemeMode,
}

/// A password credential row.
///
/// Deliberately no `Debug`: the PHC string is not a password but it is not
/// something to print in a log line either.
#[derive(Clone, PartialEq, Eq)]
pub struct PasswordCredential {
    /// The argon2id PHC string.
    pub hash: String,
    /// Whether the user must change this password after signing in.
    pub must_change: bool,
}

/// The random cookie token and the user it belongs to.
#[derive(Clone, Copy, Debug)]
pub struct NewSession<'a> {
    /// SHA-256 of the cookie value; exactly [`TOKEN_HASH_LEN`] bytes.
    pub token_hash: &'a [u8],
    /// Who signed in.
    pub user_id: Uuid,
    /// Where the request came from, when known.
    pub source_ip: Option<IpAddr>,
    /// The browser's `User-Agent`, truncated by the caller.
    pub user_agent: Option<&'a str>,
    /// When the session ends, in UTC.
    pub expires_at: OffsetDateTime,
}

/// The length of `sessions.token_hash`: the schema checks it, and so do we.
pub const TOKEN_HASH_LEN: usize = 32;

/// Why a user or session operation did not happen.
#[derive(Debug, Error)]
pub enum Error {
    /// The database refused the query.
    #[error("database: {0}")]
    Sql(#[from] sqlx::Error),
    /// Another user already has this username.
    #[error("the username {0:?} is already taken")]
    UsernameTaken(String),
    /// No user has this id.
    #[error("user {0} does not exist")]
    NotFound(Uuid),
    /// AUTH-04: the last enabled admin cannot be disabled or demoted.
    #[error("the last enabled admin cannot be disabled or demoted")]
    LastAdmin,
    /// A session token hash must be exactly [`TOKEN_HASH_LEN`] bytes.
    #[error("a session token hash must be {TOKEN_HASH_LEN} bytes, got {0}")]
    TokenHashLength(usize),
}

/// `Result` with the users error attached.
pub type Result<T> = std::result::Result<T, Error>;

/// The username rule of the schema (`^[a-z][a-z0-9._-]{1,31}$`): lower-case,
/// starts with a letter, 2 to 32 characters.
///
/// Kept in Rust too so the API can answer with a clear message before it
/// touches the database (UX-03).
pub fn valid_username(username: &str) -> bool {
    let bytes = username.as_bytes();
    if bytes.len() < 2 || bytes.len() > 32 {
        return false;
    }
    let Some((first, rest)) = bytes.split_first() else {
        return false;
    };
    first.is_ascii_lowercase()
        && rest.iter().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
        })
}

/// The canonical form of a username typed at sign-in: trimmed and lower-cased
/// (AUTH-07: usernames are lower-case, and nobody types them exactly).
pub fn normalize_username(username: &str) -> String {
    username.trim().to_lowercase()
}

/// The columns every query in this module selects, under the `u` alias.
macro_rules! user_fields {
    () => {
        "u.id, u.username, u.first_name, u.last_name, u.email, u.is_admin, \
         u.timezone, u.theme, \
         u.disabled_at is not null as disabled, u.last_login_at, u.created_at, \
         exists (select 1 from password_credentials pc where pc.user_id = u.id) as has_password, \
         coalesce((select pc.must_change from password_credentials pc where pc.user_id = u.id), \
                  false) as must_change "
    };
}

/// One user by id, or `None`.
async fn by_id<'e>(executor: impl sqlx::PgExecutor<'e>, id: Uuid) -> Result<Option<User>> {
    let sql = concat!("select ", user_fields!(), "from users u where u.id = $1");
    let user = sqlx::query_as::<_, User>(sql)
        .bind(id)
        .fetch_optional(executor)
        .await?;
    Ok(user)
}

/// One user by id; a missing row is [`Error::NotFound`].
pub async fn get(pool: &PgPool, id: Uuid) -> Result<User> {
    by_id(pool, id).await?.ok_or(Error::NotFound(id))
}

/// One user by exact username, or `None`.
///
/// Sign-in passes [`normalize_username`] output here, so "Admin" finds
/// "admin"; the stored form is always lower-case.
pub async fn find_by_username(pool: &PgPool, username: &str) -> Result<Option<User>> {
    let sql = concat!(
        "select ",
        user_fields!(),
        "from users u where u.username = $1"
    );
    let user = sqlx::query_as::<_, User>(sql)
        .bind(username)
        .fetch_optional(pool)
        .await?;
    Ok(user)
}

/// Every user, ordered by username (the Administration page, ACC-02).
pub async fn list(pool: &PgPool) -> Result<Vec<User>> {
    let sql = concat!(
        "select ",
        user_fields!(),
        "from users u order by u.username"
    );
    let users = sqlx::query_as::<_, User>(sql).fetch_all(pool).await?;
    Ok(users)
}

/// Creates a user and, when a hash is given, their password, in one
/// transaction so a failure leaves neither behind.
///
/// When `id` is [`Some`], that UUID is used for the new row; when [`None`],
/// the database default (`uuidv7()`) is used. Tests pass an explicit id
/// built from `std::process::id()` plus an atomic counter so that parallel
/// test processes never collide on the `uuidv7()` timestamp.
pub async fn create(pool: &PgPool, id: Option<Uuid>, new: &NewUser) -> Result<User> {
    let mut tx = pool.begin().await?;
    let sql = "insert into users (id, username, first_name, last_name, email, is_admin) \
               values (COALESCE($1, uuidv7()), $2, $3, $4, $5, $6) returning id";
    let id: Uuid = match sqlx::query_scalar(sql)
        .bind(id)
        .bind(&new.username)
        .bind(&new.first_name)
        .bind(&new.last_name)
        .bind(new.email.as_deref())
        .bind(new.is_admin)
        .fetch_one(&mut *tx)
        .await
    {
        Ok(id) => id,
        Err(sqlx::Error::Database(error)) if error.constraint() == Some("users_username_key") => {
            return Err(Error::UsernameTaken(new.username.clone()));
        }
        Err(error) => return Err(error.into()),
    };

    if let Some(hash) = &new.password_hash {
        let sql = "insert into password_credentials (user_id, password_hash, must_change) \
                   values ($1, $2, $3)";
        sqlx::query(sql)
            .bind(id)
            .bind(hash)
            .bind(new.must_change)
            .execute(&mut *tx)
            .await?;
    }

    let user = by_id(&mut *tx, id).await?.ok_or(Error::NotFound(id))?;
    tx.commit().await?;
    Ok(user)
}

/// Writes the complete state of a user back, refusing to leave the platform
/// without an enabled admin (AUTH-04).
///
/// The check runs inside the transaction behind a transaction-scoped
/// advisory lock, so two concurrent demotions serialise and the second one
/// sees the first one's result. Disabling a user also deletes their sessions.
pub async fn update(pool: &PgPool, id: Uuid, change: &UserChange) -> Result<User> {
    let mut tx = pool.begin().await?;
    let current = match by_id(&mut *tx, id).await? {
        Some(user) => user,
        None => return Err(Error::NotFound(id)),
    };

    let removes_enabled_admin =
        current.is_admin && !current.disabled && (!change.is_admin || change.disabled);
    if removes_enabled_admin {
        // One fixed key serialises every admin change; it is released by the
        // commit (or the rollback) of this transaction.
        sqlx::query("select pg_advisory_xact_lock($1)")
            .bind(ADMIN_GUARD_LOCK)
            .execute(&mut *tx)
            .await?;
        let others: i64 = sqlx::query_scalar(
            "select count(*) from users \
             where is_admin and disabled_at is null and id <> $1",
        )
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
        if others == 0 {
            return Err(Error::LastAdmin);
        }
    }

    apply_change(&mut tx, id, change).await?;
    let user = by_id(&mut *tx, id).await?.ok_or(Error::NotFound(id))?;
    tx.commit().await?;

    if change.disabled {
        // The rows go too: a disabled user cannot sign in, and their live
        // sessions must not survive the change.
        delete_sessions(pool, id, None).await?;
    }
    Ok(user)
}

/// Writes the user row inside `tx`.
async fn apply_change(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    id: Uuid,
    change: &UserChange,
) -> Result<()> {
    let sql = "update users set first_name = $2, last_name = $3, email = $4, is_admin = $5, \
               disabled_at = case when $6 then coalesce(disabled_at, now()) else null end, \
               updated_at = now() \
               where id = $1";
    sqlx::query(sql)
        .bind(id)
        .bind(&change.first_name)
        .bind(&change.last_name)
        .bind(change.email.as_deref())
        .bind(change.is_admin)
        .bind(change.disabled)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Updates a user's own preferences (name, timezone, theme).
///
/// This does not require admin rights and does not check the last-admin guard.
pub async fn update_preferences(pool: &PgPool, id: Uuid, prefs: &UserPreferences) -> Result<User> {
    let mut tx = pool.begin().await?;
    let _current = match by_id(&mut *tx, id).await? {
        Some(user) => user,
        None => return Err(Error::NotFound(id)),
    };

    apply_preferences(&mut tx, id, prefs).await?;
    let user = by_id(&mut *tx, id).await?.ok_or(Error::NotFound(id))?;
    tx.commit().await?;
    Ok(user)
}

/// Writes the user preferences inside `tx`.
async fn apply_preferences(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    id: Uuid,
    prefs: &UserPreferences,
) -> Result<()> {
    let sql = "update users set first_name = $2, last_name = $3, timezone = $4, theme = $5, \
               updated_at = now() \
               where id = $1";
    sqlx::query(sql)
        .bind(id)
        .bind(&prefs.first_name)
        .bind(&prefs.last_name)
        .bind(prefs.timezone.as_deref())
        .bind(prefs.theme)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Replaces a user's password (a reset, or the user changing their own).
pub async fn set_password(pool: &PgPool, id: Uuid, hash: &str, must_change: bool) -> Result<()> {
    let sql = "insert into password_credentials (user_id, password_hash, must_change, changed_at) \
               values ($1, $2, $3, now()) \
               on conflict (user_id) do update \
               set password_hash = excluded.password_hash, \
                   must_change = excluded.must_change, \
                   changed_at = now()";
    sqlx::query(sql)
        .bind(id)
        .bind(hash)
        .bind(must_change)
        .execute(pool)
        .await?;
    Ok(())
}

/// The local password of a user, or `None` for an OIDC-only account.
pub async fn password_credential(pool: &PgPool, id: Uuid) -> Result<Option<PasswordCredential>> {
    let row: Option<(String, bool)> = sqlx::query_as(
        "select password_hash, must_change from password_credentials where user_id = $1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|(hash, must_change)| PasswordCredential { hash, must_change }))
}

/// Records a successful sign-in.
pub async fn record_login(pool: &PgPool, id: Uuid) -> Result<()> {
    sqlx::query("update users set last_login_at = now(), updated_at = now() where id = $1")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Creates a session row.
///
/// `method` is one of the `login_method` enum values (`password`, `oidc`,
/// `api_token`). For `oidc`, `identity_id` names the linked `user_identities`
/// row; for other methods it must be `None` (the schema enforces this).
///
/// Expired sessions are swept in the same call, so the table stays small
/// without a separate scheduler (the schema's hourly cleanup, DB-11).
pub async fn create_session(
    pool: &PgPool,
    new: &NewSession<'_>,
    method: &str,
    identity_id: Option<Uuid>,
) -> Result<()> {
    if new.token_hash.len() != TOKEN_HASH_LEN {
        return Err(Error::TokenHashLength(new.token_hash.len()));
    }
    delete_expired_sessions(pool).await?;
    let sql = "insert into sessions (token_hash, user_id, method, source_ip, user_agent, expires_at, identity_id) \
               values ($1, $2, $3::login_method, $4::inet, $5, $6, $7)";
    sqlx::query(sql)
        .bind(new.token_hash)
        .bind(new.user_id)
        .bind(method)
        .bind(new.source_ip.map(|ip| ip.to_string()))
        .bind(new.user_agent)
        .bind(new.expires_at)
        .bind(identity_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// The user behind a session token hash, as long as the session is live and
/// the account is enabled.
///
/// An expired session or a disabled user returns `None`: the check is in the
/// query, so no caller can forget it.
pub async fn session_user(pool: &PgPool, token_hash: &[u8]) -> Result<Option<User>> {
    if token_hash.len() != TOKEN_HASH_LEN {
        return Err(Error::TokenHashLength(token_hash.len()));
    }
    let sql = concat!(
        "select ",
        user_fields!(),
        "from sessions s join users u on u.id = s.user_id \
         where s.token_hash = $1 and s.expires_at > now() and u.disabled_at is null"
    );
    let user = sqlx::query_as::<_, User>(sql)
        .bind(token_hash)
        .fetch_optional(pool)
        .await?;
    Ok(user)
}

/// Marks a session as seen, at most once every five minutes so a busy panel
/// does not write on every request.
pub async fn touch_session(pool: &PgPool, token_hash: &[u8]) -> Result<()> {
    sqlx::query(
        "update sessions set last_seen_at = now() \
         where token_hash = $1 and last_seen_at < now() - interval '5 minutes'",
    )
    .bind(token_hash)
    .execute(pool)
    .await?;
    Ok(())
}

/// Deletes one session (sign-out).
pub async fn delete_session(pool: &PgPool, token_hash: &[u8]) -> Result<()> {
    sqlx::query("delete from sessions where token_hash = $1")
        .bind(token_hash)
        .execute(pool)
        .await?;
    Ok(())
}

/// Deletes every session of a user, optionally keeping one token hash (the
/// session that is changing the password).
pub async fn delete_sessions(pool: &PgPool, user_id: Uuid, keep: Option<&[u8]>) -> Result<u64> {
    let deleted = sqlx::query(
        "delete from sessions where user_id = $1 and ($2::bytea is null or token_hash <> $2)",
    )
    .bind(user_id)
    .bind(keep)
    .execute(pool)
    .await?
    .rows_affected();
    Ok(deleted)
}

/// Deletes every expired session; returns how many rows went (DB-11).
pub async fn delete_expired_sessions(pool: &PgPool) -> Result<u64> {
    let deleted = sqlx::query("delete from sessions where expires_at <= now()")
        .execute(pool)
        .await?
        .rows_affected();
    Ok(deleted)
}

/// The advisory-lock key that serialises admin changes (`nephos` in ASCII).
const ADMIN_GUARD_LOCK: i64 = 0x6e_65_70_68_6f_73;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Database;
    use crate::TestDatabase;

    const HASH: &str = "$argon2id$v=19$m=19456,t=2,p=1$c29tZXNhbHRzb21lc2FsdA$\
                        9pXZ0m9K2q3r3H0hH1n2cQ3v0kZ1n3o5Q7s9u1w3y5A8";

    async fn fresh() -> Option<(TestDatabase, Database)> {
        let test = TestDatabase::new().await.ok()?;
        let db = Database::connect(test.url()).await.ok()?;
        Some((test, db))
    }

    fn new_user(username: &str, is_admin: bool) -> NewUser {
        NewUser {
            username: username.to_owned(),
            first_name: "First".to_owned(),
            last_name: "Last".to_owned(),
            email: None,
            is_admin,
            password_hash: Some(HASH.to_owned()),
            must_change: false,
        }
    }

    fn token(tag: u8) -> Vec<u8> {
        vec![tag; TOKEN_HASH_LEN]
    }

    #[test]
    fn usernames_follow_the_schema_rule() {
        for valid in [
            "ab",
            "tae",
            "tae.krabtong",
            "a_b-c.d9",
            "a2345678901234567890123456789012",
        ] {
            assert!(valid_username(valid), "{valid}");
        }
        for invalid in [
            "",
            "a",
            "Tae",
            "1tae",
            "tae krab",
            "tae@example.com",
            "tae\n",
            "a23456789012345678901234567890123",
        ] {
            assert!(!valid_username(invalid), "{invalid:?}");
        }
    }

    #[test]
    fn usernames_normalize_to_lower_case_and_trim() {
        assert_eq!(normalize_username("  Tae "), "tae");
        assert_eq!(normalize_username("TAE"), "tae");
    }

    #[tokio::test]
    async fn create_reads_back_with_a_password() {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        let created = create(db.pool(), None, &new_user("tae", true))
            .await
            .expect("create");
        assert_eq!(created.username, "tae");
        assert!(created.is_admin);
        assert!(created.has_password);
        assert!(!created.disabled);
        assert!(!created.must_change);

        assert_eq!(get(db.pool(), created.id).await.expect("get"), created);
        let found = find_by_username(db.pool(), "tae").await.expect("find");
        assert_eq!(found.as_ref(), Some(&created));
        assert!(
            find_by_username(db.pool(), "nobody")
                .await
                .expect("find")
                .is_none()
        );
        assert_eq!(list(db.pool()).await.expect("list").len(), 1);

        let credential = password_credential(db.pool(), created.id)
            .await
            .expect("credential")
            .expect("a credential");
        assert_eq!(credential.hash, HASH);
        assert!(!credential.must_change);
    }

    #[tokio::test]
    async fn a_duplicate_username_is_reported_not_stored() {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        create(db.pool(), None, &new_user("tae", false))
            .await
            .expect("first");
        let error = create(db.pool(), None, &new_user("tae", false))
            .await
            .expect_err("duplicate");
        assert!(
            matches!(&error, Error::UsernameTaken(name) if name == "tae"),
            "{error}"
        );
        assert_eq!(list(db.pool()).await.expect("list").len(), 1);
    }

    #[tokio::test]
    async fn a_failed_password_leaves_no_user_behind() {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        let mut broken = new_user("tae", false);
        broken.password_hash = Some("plaintext".to_owned());
        assert!(create(db.pool(), None, &broken).await.is_err());
        assert!(list(db.pool()).await.expect("list").is_empty());
    }

    #[tokio::test]
    async fn the_last_admin_cannot_be_disabled_or_demoted() {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        let admin = create(db.pool(), None, &new_user("admin", true))
            .await
            .expect("admin");

        let mut change = UserChange {
            first_name: admin.first_name.clone(),
            last_name: admin.last_name.clone(),
            email: None,
            is_admin: false,
            disabled: false,
        };
        assert!(matches!(
            update(db.pool(), admin.id, &change).await,
            Err(Error::LastAdmin)
        ));
        change.is_admin = true;
        change.disabled = true;
        assert!(matches!(
            update(db.pool(), admin.id, &change).await,
            Err(Error::LastAdmin)
        ));

        // With a second admin the same change goes through.
        let second = create(db.pool(), None, &new_user("admin2", true))
            .await
            .expect("admin2");
        change.is_admin = false;
        assert!(
            !update(db.pool(), admin.id, &change)
                .await
                .expect("demote")
                .is_admin
        );
        assert!(get(db.pool(), second.id).await.expect("second").is_admin);

        // The new last admin is protected again, from both changes.
        let mut other = UserChange {
            first_name: "A".to_owned(),
            last_name: "B".to_owned(),
            email: None,
            is_admin: false,
            disabled: false,
        };
        assert!(matches!(
            update(db.pool(), second.id, &other).await,
            Err(Error::LastAdmin)
        ));
        other.is_admin = true;
        other.disabled = true;
        assert!(matches!(
            update(db.pool(), second.id, &other).await,
            Err(Error::LastAdmin)
        ));

        // With a third admin, disabling the second one is fine.
        create(db.pool(), None, &new_user("admin3", true))
            .await
            .expect("admin3");
        assert!(
            update(db.pool(), second.id, &other)
                .await
                .expect("disable")
                .disabled
        );
    }

    #[tokio::test]
    async fn disabling_a_user_deletes_their_sessions() {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        let user = create(db.pool(), None, &new_user("tae", false))
            .await
            .expect("user");
        let token = token(1);
        create_session(
            db.pool(),
            &NewSession {
                token_hash: &token,
                user_id: user.id,
                source_ip: Some("10.10.40.5".parse().expect("ip")),
                user_agent: Some("test"),
                expires_at: OffsetDateTime::now_utc() + time::Duration::hours(1),
            },
            "password",
            None,
        )
        .await
        .expect("session");
        assert!(
            session_user(db.pool(), &token)
                .await
                .expect("lookup")
                .is_some()
        );

        let change = UserChange {
            first_name: user.first_name.clone(),
            last_name: user.last_name.clone(),
            email: None,
            is_admin: false,
            disabled: true,
        };
        update(db.pool(), user.id, &change).await.expect("disable");
        assert!(
            session_user(db.pool(), &token)
                .await
                .expect("lookup")
                .is_none(),
            "a disabled user's session is refused even if a row survived"
        );
        let remaining: i64 = sqlx::query_scalar("select count(*) from sessions")
            .fetch_one(db.pool())
            .await
            .expect("count");
        assert_eq!(remaining, 0, "the session rows are deleted too");
    }

    #[tokio::test]
    async fn sessions_expire_and_are_swept() {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        let user = create(db.pool(), None, &new_user("tae", false))
            .await
            .expect("user");
        let live = token(1);
        let expired = token(2);
        create_session(
            db.pool(),
            &NewSession {
                token_hash: &live,
                user_id: user.id,
                source_ip: None,
                user_agent: None,
                expires_at: OffsetDateTime::now_utc() + time::Duration::hours(1),
            },
            "password",
            None,
        )
        .await
        .expect("live session");
        // A session that expired before it was written cannot go through
        // `create_session` (the row checks `expires_at > created_at`), which is
        // exactly the guarantee we want; write the stale row directly.
        sqlx::query(
            "insert into sessions (token_hash, user_id, method, created_at, expires_at)              values ($1, $2, 'password', now() - interval '2 hours', now() - interval '1 hour')",
        )
        .bind(&expired)
        .bind(user.id)
        .execute(db.pool())
        .await
        .expect("stale session");
        assert!(
            session_user(db.pool(), &live)
                .await
                .expect("live")
                .is_some()
        );
        assert!(
            session_user(db.pool(), &expired)
                .await
                .expect("expired")
                .is_none()
        );

        assert_eq!(delete_expired_sessions(db.pool()).await.expect("sweep"), 1);
        assert!(
            session_user(db.pool(), &expired)
                .await
                .expect("gone")
                .is_none()
        );
        assert!(
            session_user(db.pool(), &live)
                .await
                .expect("kept")
                .is_some()
        );
    }

    #[tokio::test]
    async fn a_token_hash_must_be_32_bytes() {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        let user = create(db.pool(), None, &new_user("tae", false))
            .await
            .expect("user");
        let error = create_session(
            db.pool(),
            &NewSession {
                token_hash: &[1, 2, 3],
                user_id: user.id,
                source_ip: None,
                user_agent: None,
                expires_at: OffsetDateTime::now_utc() + time::Duration::hours(1),
            },
            "password",
            None,
        )
        .await
        .expect_err("short hash");
        assert!(matches!(error, Error::TokenHashLength(3)), "{error}");
    }

    #[tokio::test]
    async fn deleting_sessions_can_keep_the_current_one() {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        let user = create(db.pool(), None, &new_user("tae", false))
            .await
            .expect("user");
        let keep = token(1);
        let other = token(2);
        for hash in [&keep, &other] {
            create_session(
                db.pool(),
                &NewSession {
                    token_hash: hash,
                    user_id: user.id,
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
        assert_eq!(
            delete_sessions(db.pool(), user.id, Some(&keep))
                .await
                .expect("delete"),
            1
        );
        assert!(
            session_user(db.pool(), &keep)
                .await
                .expect("kept")
                .is_some()
        );
        assert!(
            session_user(db.pool(), &other)
                .await
                .expect("gone")
                .is_none()
        );
        delete_session(db.pool(), &keep).await.expect("delete one");
        assert!(
            session_user(db.pool(), &keep)
                .await
                .expect("gone")
                .is_none()
        );
    }

    #[tokio::test]
    async fn a_password_can_be_reset_and_signing_in_is_recorded() {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        let user = create(db.pool(), None, &new_user("tae", false))
            .await
            .expect("user");
        assert!(user.last_login_at.is_none());
        record_login(db.pool(), user.id).await.expect("login");
        assert!(
            get(db.pool(), user.id)
                .await
                .expect("get")
                .last_login_at
                .is_some()
        );

        let new_hash = "$argon2id$v=19$m=19456,t=2,p=1$b3RoZXJzYWx0b3RoZXJzYQ$\
                       Xk3r8bJ7v0v9i1w2z3y4A5b6C7d8E9f0G1h2I3j4K5l";
        set_password(db.pool(), user.id, new_hash, true)
            .await
            .expect("reset");
        let credential = password_credential(db.pool(), user.id)
            .await
            .expect("credential")
            .expect("row");
        assert_eq!(credential.hash, new_hash);
        assert!(credential.must_change);
        assert!(get(db.pool(), user.id).await.expect("get").must_change);
    }

    #[tokio::test]
    async fn a_missing_user_is_not_found() {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        let id = Uuid::now_v7();
        assert!(matches!(get(db.pool(), id).await, Err(Error::NotFound(_))));
        let change = UserChange {
            first_name: "A".to_owned(),
            last_name: "B".to_owned(),
            email: None,
            is_admin: false,
            disabled: false,
        };
        assert!(matches!(
            update(db.pool(), id, &change).await,
            Err(Error::NotFound(_))
        ));
    }
}
