//! Links a verified existing tailnet device without enrolling or owning it.

use std::net::IpAddr;

use uuid::Uuid;

use crate::{DB_ERROR, Machine, TsnodeCtx};

pub(crate) async fn link(
    ctx: &TsnodeCtx,
    id: Uuid,
    machine: &Machine,
) -> Result<Option<&'static str>, &'static str> {
    let client = ctx.client(machine).await?;
    let devices = client
        .list_devices()
        .await
        .map_err(|_| "cannot list Tailscale devices")?;
    let mut matches =
        devices.iter().filter(
            |device| match (&machine.adopt_device_id, &machine.adopt_hostname) {
                (Some(selector), None) => &device.id == selector,
                (None, Some(selector)) => &device.hostname == selector,
                _ => false,
            },
        );
    let device = matches.next().ok_or("the Tailscale device was not found")?;
    if matches.next().is_some()
        || device.id.is_empty()
        || !device.tags.iter().any(|tag| tag == &machine.device_tag)
    {
        return Err("the Tailscale device is ambiguous or lacks the required tag");
    }
    let ip = device
        .addresses
        .iter()
        .filter_map(|ip| ip.parse::<IpAddr>().ok())
        .min()
        .ok_or("the Tailscale device has no valid tailnet address")?;
    let result = sqlx::query("update tailscale_nodes t set ts_device_id = $2, ts_hostname = $3, tailnet_ip = $4::inet from resources own, resources vm where t.id = $1 and own.id = t.id and vm.id = t.vm_id and own.deleting_at is null and vm.deleting_at is null and t.adopted and t.ts_device_id is null")
        .bind(id).bind(&device.id).bind(&device.hostname).bind(ip.to_string()).execute(&ctx.pool).await
        .map_err(|error| if error.as_database_error().is_some_and(|e| e.is_unique_violation()) { "the Tailscale device is already linked" } else { DB_ERROR })?;
    if result.rows_affected() == 0 {
        return Ok(Some("waiting for the Tailscale node checkpoint"));
    }
    Ok(None)
}
