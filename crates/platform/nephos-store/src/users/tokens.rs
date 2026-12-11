//! Personal API token storage and transactional credential revocation.

use super::{Error, NewSession, Result, TOKEN_HASH_LEN, User, delete_expired_sessions};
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
    // AUTH-05/AUTH-06 (#596): also recheck the enrolment proof under the
    // lock, so a mint queued behind an enrolment activation sees it.
    require_authenticator_proof(&mut tx, user_id, session_hash).await?;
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

/// Starts a session only if the verified password hash still belongs to an
/// enabled user. The user lock serializes issuance with credential revocation.
pub async fn create_password_session(
    pool: &PgPool,
    new: &NewSession<'_>,
    verified_hash: &str,
    replace: Option<&[u8]>,
) -> Result<bool> {
    if new.token_hash.len() != TOKEN_HASH_LEN {
        return Err(Error::TokenHashLength(new.token_hash.len()));
    }
    delete_expired_sessions(pool).await?;
    let mut tx = pool.begin().await?;
    lock_user(&mut tx, new.user_id).await?;
    let inserted = sqlx::query(
        "insert into sessions (token_hash, user_id, method, source_ip, user_agent, expires_at) \
         select $1, u.id, 'password', $3::inet, $4, $5 \
         from users u join password_credentials pc on pc.user_id = u.id \
         where u.id = $2 and u.disabled_at is null and pc.password_hash = $6",
    )
    .bind(new.token_hash)
    .bind(new.user_id)
    .bind(new.source_ip.map(|ip| ip.to_string()))
    .bind(new.user_agent)
    .bind(new.expires_at)
    .bind(verified_hash)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if inserted == 0 {
        return Ok(false);
    }
    if let Some(previous) = replace {
        sqlx::query("delete from sessions where token_hash = $1")
            .bind(previous)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(true)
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

/// Takes the per-user row lock inside `tx`, so credential changes and
/// session issuance serialise against each other. Shared with the sibling
/// `users::totp` module, which must take the same lock before touching a
/// user's credential-adjacent state.
pub(super) async fn lock_user(tx: &mut Transaction<'_, Postgres>, user_id: Uuid) -> Result<()> {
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

/// AUTH-05/AUTH-06 (#596): an enrolled owner (`users.totp_secret_id` set)
/// may only mint from a session that proved the authenticator. Per
/// migration 0017, `totp_verified_at` is set at enrolment confirmation or
/// OTP sign-in only, and only on `password` sessions, so OIDC and
/// recovery-code sessions lack it and get [`Error::TotpProofRequired`].
/// Unenrolled owners keep the #560 behaviour: any live session may mint.
/// Runs under the per-user lock, so a state change committed while a mint
/// waits is reflected here.
async fn require_authenticator_proof(
    tx: &mut Transaction<'_, Postgres>,
    user_id: Uuid,
    session_hash: &[u8],
) -> Result<()> {
    // `require_live_session` just proved the session row exists, so this
    // join always answers exactly one row.
    let proof: bool = sqlx::query_scalar(
        "select u.totp_secret_id is null \
         or (s.method = 'password' and s.totp_verified_at is not null) \
         from sessions s join users u on u.id = s.user_id \
         where s.user_id = $1 and s.token_hash = $2",
    )
    .bind(user_id)
    .bind(session_hash)
    .fetch_one(&mut **tx)
    .await?;
    if !proof {
        return Err(Error::TotpProofRequired);
    }
    Ok(())
}

/// Ends every credential of `user_id` inside the caller's transaction: all
/// sessions except `keep`, all API tokens, and the pending TOTP state
/// (#589, AUTH-05/AUTH-06). `keep` is the session of the user changing
/// their own password, which survives a self-service change.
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
    invalidate_pending_totp(tx, user_id).await?;
    Ok(())
}

/// Deletes the user's pending TOTP state: the login challenge, the
/// enrolment, then the seed only that enrolment referenced. The enrolment
/// goes before its seed so the `on delete restrict` foreign key no longer
/// blocks the seed's deletion. The active seed behind `users.totp_secret_id`
/// is a different row and is never touched here, so a password reset keeps
/// the enrolled factor, its last-used step and the recovery codes.
async fn invalidate_pending_totp(tx: &mut Transaction<'_, Postgres>, user_id: Uuid) -> Result<()> {
    sqlx::query("delete from totp_login_challenges where user_id = $1")
        .bind(user_id)
        .execute(&mut **tx)
        .await?;
    let pending_seed: Option<Uuid> =
        sqlx::query_scalar("delete from totp_enrolments where user_id = $1 returning secret_id")
            .bind(user_id)
            .fetch_optional(&mut **tx)
            .await?;
    if let Some(seed) = pending_seed {
        sqlx::query("delete from secrets where id = $1")
            .bind(seed)
            .execute(&mut **tx)
            .await?;
    }
    Ok(())
}

#[cfg(test)]
mod totp_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Database, TestDatabase};
    use std::time::Duration;

    #[tokio::test]
    async fn concurrent_token_lookups_share_one_usage_update() {
        let Ok(test) = TestDatabase::new().await else {
            return;
        };
        let db = Database::connect(test.url()).await.expect("migrate");
        let pool = db.pool();
        let hash = [42u8; TOKEN_HASH_LEN];
        let id: Uuid = sqlx::query_scalar(
            "with owner as (insert into users (username, first_name, last_name) \
             values ('tester', 'Example', 'User') returning id) \
             insert into api_tokens (user_id, name, token_hash, expires_at, last_used_at) \
             select id, 'script', $1, now() + interval '1 day', now() - interval '1 minute' \
             from owner returning id",
        )
        .bind(hash.as_slice())
        .fetch_one(pool)
        .await
        .expect("token at the usage threshold");
        sqlx::raw_sql(
            "create table token_usage_writes (token_id uuid); \
             create function record_token_usage_write() returns trigger language plpgsql as $$ \
             begin insert into token_usage_writes values (new.id); return new; end; $$; \
             create trigger token_usage_write after update of last_used_at on api_tokens \
             for each row execute function record_token_usage_write()",
        )
        .execute(pool)
        .await
        .expect("observe each token write");

        let mut tx = pool.begin().await.expect("begin row lock");
        sqlx::query("select id from api_tokens where id = $1 for update")
            .bind(id)
            .fetch_one(&mut *tx)
            .await
            .expect("lock token");
        let (one, two, ()) = tokio::join!(
            api_token_user(pool, &hash),
            api_token_user(pool, &hash),
            async {
                tokio::time::timeout(Duration::from_secs(15), async {
                    loop {
                        let waiting: i64 = sqlx::query_scalar(
                            "select count(*) from pg_stat_activity \
                             where datname = current_database() and wait_event_type = 'Lock'",
                        )
                        .fetch_one(pool)
                        .await
                        .expect("count waiting lookups");
                        if waiting == 2 {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .expect("both lookups attempted the usage update");
                tx.commit().await.expect("unlock token");
            }
        );
        for lookup in [one, two] {
            assert_eq!(lookup.expect("lookup").expect("active token").0, id);
        }
        let writes: i64 =
            sqlx::query_scalar("select count(*) from token_usage_writes where token_id = $1")
                .bind(id)
                .fetch_one(pool)
                .await
                .expect("count usage writes");
        assert_eq!(writes, 1);
    }
}
