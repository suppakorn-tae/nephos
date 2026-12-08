//! Sign-in sessions: create, look up, touch and delete.

use super::*;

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
