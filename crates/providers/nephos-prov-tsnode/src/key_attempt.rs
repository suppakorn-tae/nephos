//! Durable enrollment key recovery before guest dispatch.

use sqlx::PgPool;
use time::{Duration, OffsetDateTime};
use ts_client::{AuthKey, TsClient};
use uuid::Uuid;

use crate::DB_ERROR;

// A normal hostname in this checkpoint means guest exec may have run.
// These prefixes distinguish the earlier key creation and revocation stages.
const MINT: &str = "nephos-tsnode-";
pub(crate) fn description(id: Uuid) -> String {
    format!("{MINT}{}", id.simple())
}
const REVOKE: &str = "revoke-key:";
pub(crate) const KEY_PENDING: &str = "waiting to resolve a Tailscale enrollment key attempt";

pub(crate) async fn reserve(pool: &PgPool, id: Uuid) -> Result<Option<String>, &'static str> {
    let attempt = description(id);
    let reserved = sqlx::query(
        "update tailscale_nodes t set ts_hostname = $2, node_scoped_key = true from resources own, resources vm
         where t.id = $1 and own.id = t.id and vm.id = t.vm_id and t.ts_hostname is null
           and t.ts_device_id is null and own.deleting_at is null and vm.deleting_at is null",
    )
    .bind(id)
    .bind(&attempt)
    .execute(pool)
    .await
    .map_err(|_| DB_ERROR)?;
    Ok((reserved.rows_affected() == 1).then_some(attempt))
}

pub(crate) async fn mint(
    pool: &PgPool,
    id: Uuid,
    client: &TsClient,
    tag: &str,
    attempt: &str,
    hostname: &str,
) -> Result<Option<AuthKey>, &'static str> {
    let key = match client.create_auth_key_with_description(tag, attempt).await {
        Ok(key) => key,
        // Tailscale may have processed the request. Preserve the description
        // even if the caller lost the response or could not decode it.
        Err(_) => return Ok(None),
    };
    let now = OffsetDateTime::now_utc();
    if key.expires <= now || key.expires > now + Duration::hours(1) || key.key.is_empty() {
        // Recovery will find and revoke this key by its description.
        return Ok(None);
    }
    // Commit before guest exec. If recovery has already claimed this key for
    // revocation, the compare-and-set fails and this worker must drop it.
    Ok(advance(pool, id, attempt, Some(hostname))
        .await?
        .then_some(key))
}

pub(crate) async fn recover(
    pool: &PgPool,
    id: Uuid,
    client: &TsClient,
    checkpoint: Option<&str>,
) -> Result<Option<&'static str>, &'static str> {
    let Some(checkpoint) = checkpoint else {
        return Ok(None);
    };
    if let Some(key_id) = checkpoint.strip_prefix(REVOKE) {
        // The ID is durable before DELETE. A 404 after a lost DELETE
        // response confirms that the old key is no longer live.
        if client.delete_auth_key(key_id).await.is_ok() {
            advance(pool, id, checkpoint, None).await?;
        }
        return Ok(Some(KEY_PENDING));
    }
    if !checkpoint.starts_with(MINT) {
        return Ok(None);
    }
    if let Ok(Some(key_id)) = client.find_auth_key_by_description(checkpoint).await {
        let revoke = format!("{REVOKE}{key_id}");
        advance(pool, id, checkpoint, Some(&revoke)).await?;
    }
    // An empty list can race an in-flight create or its visibility. Keep the
    // reservation unless a matching key was positively identified.
    Ok(Some(KEY_PENDING))
}

async fn advance(
    pool: &PgPool,
    id: Uuid,
    expected: &str,
    next: Option<&str>,
) -> Result<bool, &'static str> {
    sqlx::query(
        "update tailscale_nodes set ts_hostname = $3
         where id = $1 and ts_hostname = $2 and ts_device_id is null",
    )
    .bind(id)
    .bind(expected)
    .bind(next)
    .execute(pool)
    .await
    .map(|result| result.rows_affected() == 1)
    .map_err(|_| DB_ERROR)
}
