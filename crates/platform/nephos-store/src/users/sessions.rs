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
/// The OIDC insert locks the enabled user to serialize with account disable.
/// A disabled or missing user returns [`Error::NotFound`].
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
    let insert = sqlx::query(sql)
        .bind(new.token_hash)
        .bind(new.user_id)
        .bind(method)
        .bind(new.source_ip.map(|ip| ip.to_string()))
        .bind(new.user_agent)
        .bind(new.expires_at)
        .bind(identity_id);
    if method == "oidc" {
        let mut tx = pool.begin().await?;
        sqlx::query_scalar::<_, Uuid>(
            "select id from users where id = $1 and disabled_at is null for no key update",
        )
        .bind(new.user_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(Error::NotFound(new.user_id))?;
        insert.execute(&mut *tx).await?;
        tx.commit().await?;
    } else {
        insert.execute(pool).await?;
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::users::tests::{fresh, new_user};
    use std::time::Duration;

    #[tokio::test]
    async fn user_creation_can_retry_and_roll_back_with_its_caller() {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        let pool = db.pool();
        let mut tx = pool.begin().await.expect("outer transaction");
        let new = new_user("provisioned", false);
        let created = create_in_tx(&mut tx, None, &new)
            .await
            .expect("create user");
        assert!(matches!(
            create_in_tx(&mut tx, None, &new).await,
            Err(Error::UsernameTaken(name)) if name == new.username
        ));
        let found = find_by_username(&mut *tx, &new.username)
            .await
            .expect("lookup");
        assert_eq!(found.as_ref(), Some(&created));
        assert!(created.has_password);
        tx.rollback().await.expect("rollback");
        let found = find_by_username(pool, &new.username).await.expect("lookup");
        assert!(found.is_none());
        assert!(matches!(
            password_credential(pool, created.id).await,
            Ok(None)
        ));
    }

    async fn oidc_identity(pool: &PgPool, user_id: Uuid) -> Uuid {
        sqlx::query_scalar(
            "with secret as (
                 insert into secrets (purpose, key_id, nonce, ciphertext)
                 values ('oidc', 'test', repeat('a', 24)::bytea, ''::bytea) returning id
             ), provider as (
                 insert into identity_providers (name, issuer_url, client_id, client_secret_id)
                 select 'test', 'https://example.com', 'test', id from secret returning id
             )
             insert into user_identities (user_id, provider_id, subject)
             select $1, id, 'test-subject' from provider returning id",
        )
        .bind(user_id)
        .fetch_one(pool)
        .await
        .expect("identity fixture")
    }

    async fn oidc_session(pool: &PgPool, user_id: Uuid, identity_id: Uuid) -> Result<()> {
        create_session(
            pool,
            &NewSession {
                token_hash: &[4; TOKEN_HASH_LEN],
                user_id,
                source_ip: None,
                user_agent: None,
                expires_at: OffsetDateTime::now_utc() + time::Duration::hours(1),
            },
            "oidc",
            Some(identity_id),
        )
        .await
    }

    async fn wait_for_locks(pool: &PgPool, expected: i64) {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let waiting: i64 = sqlx::query_scalar(
                    "select count(*) from pg_stat_activity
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

    #[tokio::test]
    async fn oidc_session_and_disable_serialize_in_both_orders() {
        for session_first in [false, true] {
            let Some((_test, db)) = fresh().await else {
                return;
            };
            let pool = db.pool();
            let user = create(pool, None, &new_user("provisioned", false))
                .await
                .expect("user");
            let identity = oidc_identity(pool, user.id).await;
            let mut gate = pool.begin().await.expect("lock gate transaction");
            sqlx::query("select id from users where id = $1 for update")
                .bind(user.id)
                .execute(&mut *gate)
                .await
                .expect("hold user row lock");

            let start_session = || {
                let pool = pool.clone();
                tokio::spawn(async move { oidc_session(&pool, user.id, identity).await })
            };
            let disable = || {
                let pool = pool.clone();
                let change = UserChange {
                    first_name: user.first_name.clone(),
                    last_name: user.last_name.clone(),
                    email: None,
                    is_admin: false,
                    disabled: true,
                };
                tokio::spawn(async move { update(&pool, user.id, &change).await })
            };
            let (session, disable) = if session_first {
                let first = start_session();
                wait_for_locks(pool, 1).await;
                (first, disable())
            } else {
                let first = disable();
                wait_for_locks(pool, 1).await;
                (start_session(), first)
            };
            wait_for_locks(pool, 2).await;
            gate.commit().await.expect("release both queued operations");
            let session = session.await.expect("session task");
            let disabled = disable.await.expect("disable task").expect("disable");
            assert!(disabled.disabled);
            if session_first {
                session.expect("session commits before disable");
            } else {
                assert!(matches!(session, Err(Error::NotFound(id)) if id == user.id));
            }
            let remaining: i64 = sqlx::query_scalar("select count(*) from sessions")
                .fetch_one(pool)
                .await
                .expect("count sessions");
            assert_eq!(remaining, 0);
        }
    }
}
