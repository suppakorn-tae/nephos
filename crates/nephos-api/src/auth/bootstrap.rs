//! The first administrator, from `NEPHOS_BOOTSTRAP_ADMIN` (AUTH-01, AUTH-04).
//!
//! On the first start of a fresh installation there is nobody who can sign
//! in, so the server creates one administrator from `NEPHOS_BOOTSTRAP_ADMIN`
//! (the username) with a random password and prints that password once. The
//! variable is meant to be unset afterwards; setting it again does nothing
//! once an admin exists, so a restart is never a back door.
//!
//! The password is not logged through `tracing`: the caller prints it on
//! stdout as plain text, where an operator reads it from the start-up
//! terminal (see `nephos serve`). The type that carries it redacts itself in
//! `Debug` and zeroizes on drop ([`GeneratedPassword`]).
//!
//! Two processes starting at the same moment (a restart that overlaps) are
//! serialised with a transaction-scoped advisory lock, so exactly one admin
//! is created.

use nephos_store::users;
use sqlx::PgPool;
use uuid::Uuid;

use super::error::Error;
use super::password;

/// The advisory-lock key for the first-admin creation ("nephos" in ASCII plus
/// a version byte), so two starting processes cannot both create one.
const BOOTSTRAP_LOCK: i64 = 0x6e_65_70_68_6f_73_01;

/// What the first start created, for the operator to read once.
pub struct Bootstrap {
    /// The administrator's username, as stored.
    pub username: String,
    /// The generated password; print it and forget it.
    pub password: password::GeneratedPassword,
}

/// Creates the first administrator when the database has none.
///
/// `username` is `NEPHOS_BOOTSTRAP_ADMIN`; `None` (the normal case after the
/// first start) does nothing. When an admin already exists, nothing happens
/// either: the password is only ever shown on the very first creation.
pub async fn bootstrap_admin(
    pool: &PgPool,
    username: Option<&str>,
) -> Result<Option<Bootstrap>, Error> {
    let Some(username) = username else {
        return Ok(None);
    };
    let username = users::normalize_username(username);
    if !users::valid_username(&username) {
        return Err(Error::InvalidUsername);
    }

    let mut tx = pool.begin().await?;
    // Held until the transaction ends: a concurrent start waits here and then
    // sees the admin the first one created.
    sqlx::query("select pg_advisory_xact_lock($1)")
        .bind(BOOTSTRAP_LOCK)
        .execute(&mut *tx)
        .await?;
    let admins: i64 = sqlx::query_scalar("select count(*) from users where is_admin")
        .fetch_one(&mut *tx)
        .await?;
    if admins > 0 {
        tx.commit().await?;
        return Ok(None);
    }

    let generated = password::generate();
    let hash = password::hash(generated.expose())?;
    let insert = "insert into users (username, first_name, last_name, is_admin) \
                  values ($1, $2, $3, true) returning id";
    let id: Uuid = sqlx::query_scalar(insert)
        .bind(&username)
        .bind("Nephos")
        .bind("Admin")
        .fetch_one(&mut *tx)
        .await
        .map_err(|error| match &error {
            sqlx::Error::Database(database)
                if database.constraint() == Some("users_username_key") =>
            {
                Error::UsernameTaken(username.clone())
            }
            _ => Error::from(error),
        })?;
    sqlx::query(
        "insert into password_credentials (user_id, password_hash, must_change) \
         values ($1, $2, true)",
    )
    .bind(id)
    .bind(&hash)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Some(Bootstrap {
        username,
        password: generated,
    }))
}
