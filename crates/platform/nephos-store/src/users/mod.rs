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
    /// AUTH-05/AUTH-06 (#596): an enrolled owner may only mint a personal
    /// API token from a session that proved the authenticator.
    #[error("minting a token needs an authenticator-verified session")]
    TotpProofRequired,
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

mod preferences;
mod sessions;
mod tokens;
/// Local TOTP two-factor sign-in: persisted password sign-in challenges
/// (AUTH-05, AUTH-06, EP-08, #590).
pub mod totp;

pub use preferences::{ThemeMode, UserPreferences, update_preferences};
pub use sessions::{
    NewSession, TOKEN_HASH_LEN, create_session, delete_expired_sessions, delete_session,
    delete_sessions, session_user, touch_session,
};
pub use tokens::{
    ApiToken, api_token_user, create_api_token, create_password_session, list_api_tokens,
    revoke_api_token, set_password, set_password_and_end_credentials,
};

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
pub async fn find_by_username<'e>(
    executor: impl sqlx::PgExecutor<'e>,
    username: &str,
) -> Result<Option<User>> {
    let sql = concat!(
        "select ",
        user_fields!(),
        "from users u where u.username = $1"
    );
    let user = sqlx::query_as::<_, User>(sql)
        .bind(username)
        .fetch_optional(executor)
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
    let user = create_in_tx(&mut tx, id, new).await?;
    tx.commit().await?;
    Ok(user)
}

/// Creates a user and optional password inside the caller's transaction.
/// A duplicate username leaves the transaction usable for a retry.
pub async fn create_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    id: Option<Uuid>,
    new: &NewUser,
) -> Result<User> {
    let sql = "insert into users (id, username, first_name, last_name, email, is_admin) \
               values (COALESCE($1, uuidv7()), $2, $3, $4, $5, $6) \
               on conflict on constraint users_username_key do nothing returning id";
    let id: Uuid = sqlx::query_scalar(sql)
        .bind(id)
        .bind(&new.username)
        .bind(&new.first_name)
        .bind(&new.last_name)
        .bind(new.email.as_deref())
        .bind(new.is_admin)
        .fetch_optional(&mut **tx)
        .await?
        .ok_or_else(|| Error::UsernameTaken(new.username.clone()))?;

    if let Some(hash) = &new.password_hash {
        let sql = "insert into password_credentials (user_id, password_hash, must_change) \
                   values ($1, $2, $3)";
        sqlx::query(sql)
            .bind(id)
            .bind(hash)
            .bind(new.must_change)
            .execute(&mut **tx)
            .await?;
    }

    by_id(&mut **tx, id).await?.ok_or(Error::NotFound(id))
}

/// Writes the complete state of a user back, refusing to leave the platform
/// without an enabled admin (AUTH-04).
///
/// The check runs inside the transaction behind a transaction-scoped
/// advisory lock, so two concurrent demotions serialise and the second one
/// sees the first one's result. Disabling a user also ends their credentials.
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
    if change.disabled {
        tokens::end_credentials(&mut tx, id, None).await?;
    }
    let user = by_id(&mut *tx, id).await?.ok_or(Error::NotFound(id))?;
    tx.commit().await?;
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

/// The advisory-lock key that serialises admin changes (`nephos` in ASCII).
const ADMIN_GUARD_LOCK: i64 = 0x6e_65_70_68_6f_73;

#[cfg(test)]
mod tests;
