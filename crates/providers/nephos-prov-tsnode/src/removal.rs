//! Removes a node's tailnet identity before releasing its stored checkpoint.

use uuid::Uuid;

use crate::{DB_ERROR, Machine, TsnodeCtx, key_attempt, matching_device};

pub(crate) async fn delete(
    ctx: &TsnodeCtx,
    id: Uuid,
) -> Result<Option<&'static str>, &'static str> {
    let node: Option<Machine> = sqlx::query_as(
        "select t.node_type::text, t.vm_id, v.vmid, (r.deleting_at is not null) as vm_deleting,
                t.ts_hostname, t.ts_device_id, t.connection_id, c.tailnet, c.oauth_client_id, c.device_tag,
                t.node_scoped_key, t.key_attempt_marker, t.adopted, t.adopt_device_id, t.adopt_hostname
         from tailscale_nodes t join tailscale_connections c on c.id = t.connection_id
         left join virtual_machines v on v.id = t.vm_id
         left join resources r on r.id = v.id where t.id = $1",
    )
    .bind(id)
    .fetch_optional(&ctx.pool)
    .await
    .map_err(|_| DB_ERROR)?;
    let Some(node) = node else { return Ok(None) };
    if node.ts_hostname.is_none() && node.ts_device_id.is_none() {
        return Ok(None);
    }
    if node.adopted {
        return unlink(ctx, id, &node).await;
    }
    if !node.node_scoped_key {
        return Err(
            "the legacy Tailscale enrollment key cannot be verified; revoke it before removal",
        );
    }
    let client = ctx.client(&node).await?;
    if let Some(wait) = key_attempt::recover(
        &ctx.pool,
        id,
        &client,
        node.ts_hostname.as_deref(),
        node.key_attempt_marker.as_deref(),
    )
    .await?
    {
        return Ok(Some(wait));
    }
    let legacy = key_attempt::legacy_description(id);
    let description = node.key_attempt_marker.as_deref().unwrap_or(&legacy);
    if let Some(key) = client
        .find_auth_key_by_description(description)
        .await
        .map_err(|_| "cannot find the Tailscale enrollment key")?
    {
        client
            .delete_auth_key(&key)
            .await
            .map_err(|_| "cannot revoke the Tailscale enrollment key")?;
    }
    let devices = client
        .list_devices()
        .await
        .map_err(|_| "cannot list Tailscale devices")?;
    let hostname = node
        .ts_hostname
        .clone()
        .unwrap_or_else(|| format!("nephos-{}", id.simple()));
    let device = if let Some(device_id) = node.ts_device_id.as_deref() {
        devices.iter().find(|device| device.id == device_id)
    } else {
        matching_device(&devices, &hostname, &node.device_tag)?
    };
    if let Some(device) = device {
        if node.node_type == "network" {
            client
                .set_routes(&device.id, &[])
                .await
                .map_err(|_| "cannot remove Tailscale routes")?;
        }
        client
            .delete_device(&device.id)
            .await
            .map_err(|_| "cannot remove the Tailscale device")?;
    }
    let result = sqlx::query(
        "update tailscale_nodes set ts_device_id = null, ts_hostname = null, tailnet_ip = null,
             key_attempt_marker = null
         where id = $1 and ts_device_id is not distinct from $2 and ts_hostname is not distinct from $3
           and key_attempt_marker is not distinct from $4",
    )
    .bind(id)
    .bind(&node.ts_device_id)
    .bind(&node.ts_hostname)
    .bind(&node.key_attempt_marker)
    .execute(&ctx.pool)
    .await
    .map_err(|_| DB_ERROR)?;
    if result.rows_affected() == 0 {
        return Ok(Some("waiting for the Tailscale node checkpoint"));
    }
    Ok(None)
}

async fn unlink(
    ctx: &TsnodeCtx,
    id: Uuid,
    node: &Machine,
) -> Result<Option<&'static str>, &'static str> {
    let result = sqlx::query("update tailscale_nodes set ts_device_id = null, ts_hostname = null, tailnet_ip = null where id = $1 and ts_device_id is not distinct from $2 and ts_hostname is not distinct from $3")
        .bind(id).bind(&node.ts_device_id).bind(&node.ts_hostname).execute(&ctx.pool).await.map_err(|_| DB_ERROR)?;
    if result.rows_affected() == 0 {
        return Ok(Some("waiting for the Tailscale node checkpoint"));
    }
    Ok(None)
}
