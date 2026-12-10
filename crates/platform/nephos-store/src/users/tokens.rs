//! Personal API token storage and transactional credential revocation.

use super::{Error, Result, User};
use sqlx::{FromRow, PgPool, Postgres, Transaction};
use time::OffsetDateTime;
use uuid::Uuid;

/// Metadata that can be shown to the token's owner.
#[derive(FromRow)]
pub struct ApiToken {
    /// The token's permanent ID.
    pub id: Uuid,
    /// The name chosen by the owner.
    pub name: String,
    /// When the token was issued.
    pub created_at: OffsetDateTime,
    /// When the token expires.
    pub expires_at: OffsetDateTime,
    /// The last recorded use, if any.
    pub last_used_at: Option<OffsetDateTime>,
    /// When the token was revoked, if ever.
    pub revoked_at: Option<OffsetDateTime>,
}

/// Creates a token using a live session. Returns `None` on a name conflict.
pub async fn create_api_token(
    pool: &PgPool,
    user_id: Uuid,
    session_hash: &[u8],
    name: &str,
    token_hash: &[u8],
    expires_in_days: i32,
) -> Result<Option<ApiToken>> {
    let mut tx = pool.begin().await?;
    lock_user(&mut tx, user_id).await?;
    // Recheck after taking the lock so a reset or disable cannot leave a
    // token minted by a session it just ended.
    require_live_session(&mut tx, user_id, session_hash).await?;
    let token = sqlx::query_as(
        "insert into api_tokens (user_id, name, token_hash, expires_at) \
         values ($1, $2, $3, now() + make_interval(days => $4)) \
         on conflict (user_id, name) do nothing \
         returning id, name, created_at, expires_at, last_used_at, revoked_at",
    )
    .bind(user_id)
    .bind(name)
    .bind(token_hash)
    .bind(expires_in_days)
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(token)
}

/// Lists all of the owner's tokens, including expired and revoked ones.
pub async fn list_api_tokens(pool: &PgPool, user_id: Uuid) -> Result<Vec<ApiToken>> {
    Ok(sqlx::query_as(
        "select id, name, created_at, expires_at, last_used_at, revoked_at \
         from api_tokens where user_id = $1 order by created_at desc, id desc",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await?)
}

/// Revokes an owned token and preserves its original revocation time.
/// Returns whether a matching token exists for this owner.
pub async fn revoke_api_token(pool: &PgPool, user_id: Uuid, id: Uuid) -> Result<bool> {
    Ok(sqlx::query(
        "update api_tokens set revoked_at = coalesce(revoked_at, now()) \
         where user_id = $1 and id = $2",
    )
    .bind(user_id)
    .bind(id)
    .execute(pool)
    .await?
    .rows_affected()
        != 0)
}

#[derive(FromRow)]
struct TokenCaller {
    token_id: Uuid,
    #[sqlx(flatten)]
    user: User,
}

/// Looks up a usable token by its unique hash and records use at most once
/// per minute, including when several requests use it concurrently.
pub async fn api_token_user(pool: &PgPool, token_hash: &[u8]) -> Result<Option<(Uuid, User)>> {
    let token = sqlx::query_as::<_, TokenCaller>(concat!(
        "with active as (select t.id as token_id, ",
        user_fields!(),
        "from api_tokens t join users u on u.id = t.user_id \
         where t.token_hash = $1 and t.revoked_at is null and t.expires_at > now() \
         and u.disabled_at is null), \
         touched as (update api_tokens t set last_used_at = now() from active a \
         where t.id = a.token_id and t.revoked_at is null \
         and (t.last_used_at is null or t.last_used_at <= now() - interval '1 minute')) \
         select * from active"
    ))
    .bind(token_hash)
    .fetch_optional(pool)
    .await?;
    Ok(token.map(|token| (token.token_id, token.user)))
}

/// Resets the password and ends every session and API token.
pub async fn set_password(pool: &PgPool, id: Uuid, hash: &str, must_change: bool) -> Result<()> {
    replace_password(pool, id, hash, must_change, None).await
}

/// Changes the password, keeping only the browser session that changed it.
pub async fn set_password_and_end_credentials(
    pool: &PgPool,
    id: Uuid,
    hash: &str,
    session_hash: &[u8],
) -> Result<()> {
    replace_password(pool, id, hash, false, Some(session_hash)).await
}

async fn replace_password(
    pool: &PgPool,
    id: Uuid,
    hash: &str,
    must_change: bool,
    keep: Option<&[u8]>,
) -> Result<()> {
    let mut tx = pool.begin().await?;
    lock_user(&mut tx, id).await?;
    if let Some(session_hash) = keep {
        require_live_session(&mut tx, id, session_hash).await?;
    }
    sqlx::query(
        "insert into password_credentials (user_id, password_hash, must_change, changed_at) \
         values ($1, $2, $3, now()) \
         on conflict (user_id) do update \
         set password_hash = excluded.password_hash, must_change = excluded.must_change, changed_at = now()",
    )
    .bind(id)
    .bind(hash)
    .bind(must_change)
    .execute(&mut *tx)
    .await?;
    end_credentials(&mut tx, id, keep).await?;
    tx.commit().await?;
    Ok(())
}

async fn lock_user(tx: &mut Transaction<'_, Postgres>, user_id: Uuid) -> Result<()> {
    sqlx::query_scalar::<_, Uuid>("select id from users where id = $1 for no key update")
        .bind(user_id)
        .fetch_optional(&mut **tx)
        .await?
        .ok_or(Error::NotFound(user_id))?;
    Ok(())
}

async fn require_live_session(
    tx: &mut Transaction<'_, Postgres>,
    user_id: Uuid,
    session_hash: &[u8],
) -> Result<()> {
    let session_live: bool = sqlx::query_scalar(
        "select exists (select 1 from sessions s join users u on u.id = s.user_id \
         where s.user_id = $1 and s.token_hash = $2 and s.expires_at > statement_timestamp() \
         and u.disabled_at is null)",
    )
    .bind(user_id)
    .bind(session_hash)
    .fetch_one(&mut **tx)
    .await?;
    if !session_live {
        return Err(Error::NotFound(user_id));
    }
    Ok(())
}

pub(super) async fn end_credentials(
    tx: &mut Transaction<'_, Postgres>,
    user_id: Uuid,
    keep: Option<&[u8]>,
) -> Result<()> {
    sqlx::query(
        "with ended as (delete from sessions where user_id = $1 \
         and ($2::bytea is null or token_hash <> $2)) \
         update api_tokens set revoked_at = now() where user_id = $1 and revoked_at is null",
    )
    .bind(user_id)
    .bind(keep)
    .execute(&mut **tx)
    .await?;
    Ok(())
}
