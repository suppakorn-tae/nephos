//! Enrolls and records the Tailscale device for a VPC gateway.

use nephos_store::{secrets::SecretId, tailscale::gateway::key_purpose};
use sqlx::{Postgres, Transaction};
use time::{Duration, OffsetDateTime};
use ts_client::TsClient;
use uuid::Uuid;

use super::{DB_ERROR, TsnodeCtx, matching_device, record_device};

#[derive(sqlx::FromRow)]
struct Network {
    ts_hostname: Option<String>,
    ts_device_id: Option<String>,
    gateway_ready: bool,
    tailnet: String,
    oauth_client_id: String,
    oauth_secret_id: Uuid,
    device_tag: String,
}

pub(super) async fn reconcile(
    ctx: &TsnodeCtx,
    id: Uuid,
) -> Result<Option<&'static str>, &'static str> {
    let mut tx = ctx.pool.begin().await.map_err(|_| DB_ERROR)?;
    // The row lock serializes discovery, issuance, and the encrypted handoff.
    // If a transaction fails, its key was never visible to a gateway.
    let network: Network = sqlx::query_as(
        "select t.ts_hostname, t.ts_device_id, c.tailnet,
                c.oauth_client_id, c.oauth_secret_id, c.device_tag,
                exists(select 1 from vpc_gateways g join resources gr on gr.id = g.id
                       join resources v on v.id = g.vpc_id
                       where g.vpc_id = t.vpc_id and g.ct_vmid is not null and g.host_id is not null
                         and gr.phase = 'ready' and gr.deleting_at is null and v.deleting_at is null)
                  as gateway_ready
         from tailscale_nodes t join tailscale_connections c on c.id = t.connection_id
         join resources r on r.id = t.id
         where t.id = $1 and t.node_type = 'network' and r.deleting_at is null
         for update of t for share of r",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await
    .map_err(|_| DB_ERROR)?;
    if network.ts_device_id.is_some() {
        return Ok(None);
    }
    if !network.gateway_ready {
        return Ok(Some("waiting for the VPC gateway"));
    }

    let hostname = format!("nephos-{}", id.simple());
    if network
        .ts_hostname
        .as_ref()
        .is_some_and(|stored| stored != &hostname)
    {
        return Err("the stored Tailscale hostname does not match the network");
    }
    let client = ctx.network_client(&mut tx, &network).await?;
    let devices = client
        .list_devices()
        .await
        .map_err(|_| "cannot list Tailscale devices")?;
    let purpose = key_purpose(id);
    if let Some(device) = matching_device(&devices, &hostname, &network.device_tag)? {
        if !record_device(&mut *tx, id, device, network.ts_hostname.as_deref()).await? {
            return Ok(Some("waiting to record the gateway Tailscale device"));
        }
        sqlx::query("delete from secrets where purpose = $1")
            .bind(&purpose)
            .execute(&mut *tx)
            .await
            .map_err(|_| DB_ERROR)?;
        tx.commit().await.map_err(|_| DB_ERROR)?;
        return Ok(None);
    }

    if network.ts_hostname.is_some() {
        // When Tailscale is slow to report a device, or a prior join outcome is
        // unknown, only the original one-use key may be presented.
        let usable: bool = sqlx::query_scalar(
            "select exists(select 1 from secrets where purpose = $1
                           and created_at > now() - interval '1 hour')",
        )
        .bind(&purpose)
        .fetch_one(&mut *tx)
        .await
        .map_err(|_| DB_ERROR)?;
        if !usable {
            sqlx::query("delete from secrets where purpose = $1")
                .bind(&purpose)
                .execute(&mut *tx)
                .await
                .map_err(|_| DB_ERROR)?;
            tx.commit().await.map_err(|_| DB_ERROR)?;
            return Err("Tailscale enrollment expired without a verified device");
        }
    } else {
        let key = client
            .create_auth_key(&network.device_tag)
            .await
            .map_err(|_| "cannot create the gateway's Tailscale key")?;
        let now = OffsetDateTime::now_utc();
        if key.key.is_empty() || key.expires <= now || key.expires > now + Duration::hours(1) {
            return Err("Tailscale returned an invalid gateway enrollment key");
        }
        ctx.secrets
            .put_in_tx(&mut tx, &purpose, key.key.as_bytes())
            .await
            .map_err(|_| "cannot store the gateway's Tailscale key")?;
        sqlx::query("update tailscale_nodes set ts_hostname = $2 where id = $1")
            .bind(id)
            .bind(&hostname)
            .execute(&mut *tx)
            .await
            .map_err(|_| DB_ERROR)?;
        tx.commit().await.map_err(|_| DB_ERROR)?;
    }
    Ok(Some("waiting for Tailscale to report the enrolled gateway"))
}

impl TsnodeCtx {
    async fn network_client(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        network: &Network,
    ) -> Result<TsClient, &'static str> {
        let secret = self
            .secrets
            .get_in_tx(tx, SecretId::from_uuid(network.oauth_secret_id))
            .await
            .map_err(|_| "cannot read the Tailscale OAuth secret")?;
        let secret = std::str::from_utf8(secret.expose())
            .map_err(|_| "invalid Tailscale OAuth secret encoding")?;
        TsClient::with_base_url(
            self.api_base
                .as_deref()
                .unwrap_or(ts_client::DEFAULT_BASE_URL),
            &network.tailnet,
            &network.oauth_client_id,
            secret,
        )
        .map_err(|_| "cannot configure the Tailscale client")
    }
}

#[cfg(test)]
#[path = "network_tests.rs"]
mod tests;
