//! Registers a gateway's tailnet identity and issues its one-time enrollment key.

use nephos_store::{secrets::SecretStore, tailscale};
use sqlx::PgPool;
use ts_client::{AuthKey, TsClient};
use uuid::Uuid;

use crate::{
    DB_ERROR, DEVICE_PENDING, Machine, TsnodeCtx, key_attempt, matching_device, record_device,
};

/// The assigned gateway allowed to request the network node's key.
pub struct GatewayPlacement {
    pub gateway_id: Uuid,
    pub host_id: Uuid,
    pub vmid: i32,
}

pub(super) async fn reconcile(
    ctx: &TsnodeCtx,
    id: Uuid,
    node: &Machine,
) -> Result<Option<&'static str>, &'static str> {
    if node.ts_device_id.is_some() {
        return Ok(None);
    }
    let client = ctx.client(node).await?;
    let checkpoint = node.ts_hostname.as_deref();
    if let Some(wait) = key_attempt::recover(
        &ctx.pool,
        id,
        &client,
        checkpoint,
        node.key_attempt_marker.as_deref(),
    )
    .await?
    {
        return Ok(Some(wait));
    }
    let hostname = format!("nephos-{}", id.simple());
    if checkpoint.is_some_and(|stored| stored != hostname) {
        return Err("the stored Tailscale hostname does not match the network");
    }
    match observe(&ctx.pool, id, &client, &node.device_tag, checkpoint).await? {
        Some(true) => Ok(None),
        _ => Ok(Some(DEVICE_PENDING)),
    }
}

async fn observe(
    pool: &PgPool,
    id: Uuid,
    client: &TsClient,
    tag: &str,
    checkpoint: Option<&str>,
) -> Result<Option<bool>, &'static str> {
    let devices = client
        .list_devices()
        .await
        .map_err(|_| "cannot list Tailscale devices")?;
    let hostname = format!("nephos-{}", id.simple());
    let Some(device) = matching_device(&devices, &hostname, tag)? else {
        return Ok(None);
    };
    record_device(pool, id, device, checkpoint).await.map(Some)
}

/// Issue a key during a config pull. The caller holds it in memory only.
pub async fn gateway_auth_key(
    pool: &PgPool,
    secrets: &SecretStore,
    api_base: Option<&str>,
    id: Uuid,
    gateway: &GatewayPlacement,
) -> Result<Option<AuthKey>, &'static str> {
    let connection: Option<(Uuid, String, String, String)> = sqlx::query_as(
        "select t.connection_id, c.tailnet, c.oauth_client_id, c.device_tag
         from tailscale_nodes t join tailscale_connections c on c.id = t.connection_id
         where t.id = $1 and t.node_type = 'network'
           and t.ts_hostname is null and t.ts_device_id is null",
    )
    .bind(id)
    .fetch_optional(pool)
    .await
    .map_err(|_| DB_ERROR)?;
    let Some((connection_id, tailnet, client_id, tag)) = connection else {
        return Ok(None);
    };
    let secret = tailscale::connection_secret(pool, secrets, connection_id)
        .await
        .map_err(|_| "cannot read the Tailscale OAuth secret")?
        .ok_or("the Tailscale OAuth secret is unavailable")?;
    let client = TsClient::with_base_url(
        api_base.unwrap_or(ts_client::DEFAULT_BASE_URL),
        &tailnet,
        &client_id,
        secret,
    )
    .map_err(|_| "the Tailscale connection is invalid")?;
    if observe(pool, id, &client, &tag, None).await?.is_some() {
        return Ok(None);
    }
    let Some(attempt) = key_attempt::reserve(pool, id, Some(gateway)).await? else {
        return Ok(None);
    };
    let hostname = format!("nephos-{}", id.simple());
    key_attempt::mint(pool, id, &client, &tag, &attempt, &hostname).await
}

#[cfg(test)]
#[path = "network_tests.rs"]
mod tests;
