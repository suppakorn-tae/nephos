//! Durable enrollment key recovery before a key is handed to the machine or gateway.

use sqlx::PgPool;
use time::{Duration, OffsetDateTime};
use ts_client::{AuthKey, TsClient};
use uuid::Uuid;

use crate::{DB_ERROR, GatewayPlacement};

// A normal hostname means the one-time key may have been handed off.
// These prefixes distinguish the earlier key creation and revocation stages.
const KEY_LIFETIME: Duration = Duration::hours(1);
const MINT: &str = "nephos-tsnode-";
pub(crate) fn description(id: Uuid) -> String {
    format!("{MINT}{}", id.simple())
}
const REVOKE: &str = "revoke-key:";
pub(crate) const KEY_PENDING: &str = "waiting to resolve a Tailscale enrollment key attempt";

pub(crate) async fn reserve(
    pool: &PgPool,
    id: Uuid,
    gateway: Option<&GatewayPlacement>,
) -> Result<Option<String>, &'static str> {
    let attempt = description(id);
    let reserved = sqlx::query(
        "update tailscale_nodes t set ts_hostname = $2, node_scoped_key = true, key_reserved_at = now()
         where t.id = $1 and t.ts_hostname is null and t.ts_device_id is null
           and exists (select 1 from resources own where own.id = t.id
                       and own.deleting_at is null for share)
           and (
             (t.node_type = 'machine' and $3::uuid is null and exists (
               select 1 from resources vm where vm.id = t.vm_id and vm.deleting_at is null
             )) or
             (t.node_type = 'network' and exists (
               select 1 from vpc_gateways g join resources gr on gr.id = g.id
               join resources v on v.id = g.vpc_id
               where g.vpc_id = t.vpc_id and g.id = $3 and g.host_id = $4 and g.ct_vmid = $5
                 and gr.phase = 'ready' and gr.deleting_at is null and v.deleting_at is null
             ))
           )",
    )
    .bind(id)
    .bind(&attempt)
    .bind(gateway.map(|g| g.gateway_id))
    .bind(gateway.map(|g| g.host_id))
    .bind(gateway.map(|g| g.vmid))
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
    if key.expires <= now || key.expires > now + KEY_LIFETIME || key.key.is_empty() {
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
    let expired_before = OffsetDateTime::now_utc() - KEY_LIFETIME;
    match client.find_auth_key_by_description(checkpoint).await {
        Ok(Some(key_id)) => {
            let revoke = format!("{REVOKE}{key_id}");
            advance(pool, id, checkpoint, Some(&revoke)).await?;
        }
        Ok(None) => {
            // A fresh empty list can race key creation or visibility. Once
            // the lifetime has elapsed, a successful lookup can release it.
            sqlx::query(
                "update tailscale_nodes set ts_hostname = null, key_reserved_at = null
                 where id = $1 and ts_hostname = $2 and ts_device_id is null
                   and node_scoped_key and key_reserved_at <= $3",
            )
            .bind(id)
            .bind(checkpoint)
            .bind(expired_before)
            .execute(pool)
            .await
            .map_err(|_| DB_ERROR)?;
        }
        Err(_) => {}
    }
    Ok(Some(KEY_PENDING))
}

async fn advance(
    pool: &PgPool,
    id: Uuid,
    expected: &str,
    next: Option<&str>,
) -> Result<bool, &'static str> {
    sqlx::query(
        "update tailscale_nodes set ts_hostname = $3, key_reserved_at = null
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
