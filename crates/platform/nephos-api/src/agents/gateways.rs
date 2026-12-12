//! The gateway section of a host's desired config (AD-06).

use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::str::FromStr as _;
use std::sync::Arc;

use nephos_core::ResourceId;
use nephos_proto::{
    DhcpReservation, GatewayConfig, TailscaleAuthKey, TailscaleConfig, TunnelConfig, TunnelToken,
    VPC_MTU,
};
use nephos_prov_tsnode::{GatewayPlacement, gateway_auth_key};
use nephos_store::{secrets::SecretStore, vpc_tunnel};
use sqlx::PgPool;
use time::OffsetDateTime;
use tokio::sync::Mutex;
use uuid::Uuid;

use super::AgentError;
use crate::AppState;

/// Every gateway placed on `host_id` that has a container (AD-06, NET-11),
/// with the DHCP reservations of its VPC: every VM that has an address, in
/// address order. The gateway's own leg (`.2`, #246) is never a VM address,
/// so no reservation can collide with it.
pub(super) async fn gateways_for_host(
    state: &AppState,
    host_id: Uuid,
) -> Result<Vec<GatewayConfig>, AgentError> {
    let pool = state.db().pool();
    state.gateway_keys.expire().await;
    let placed: Vec<(Uuid, Uuid, i32, String)> = sqlx::query_as(
        "select g.id, g.vpc_id, g.ct_vmid, r.name as vpc_name \
         from vpc_gateways g join resources r on r.id = g.vpc_id \
         where g.host_id = $1 and g.ct_vmid is not null order by g.id",
    )
    .bind(host_id)
    .fetch_all(pool)
    .await?;

    let mut gateways = Vec::with_capacity(placed.len());
    for (gateway_id, vpc_id, vmid, vpc_name) in placed {
        let ct_vmid = u32::try_from(vmid)
            .map_err(|_| AgentError::Internal(format!("gateway {gateway_id} has vmid {vmid}")))?;
        let secrets = state
            .secrets()
            .ok_or(AgentError::Unavailable("secret store unavailable"))?;
        let tunnel = vpc_tunnel::vpc_tunnel(pool, secrets, vpc_id)
            .await
            .map_err(|_| AgentError::Internal("could not read VPC tunnel".into()))?
            .map(|tunnel| {
                let token = std::str::from_utf8(tunnel.token.expose()).map_err(|_| {
                    AgentError::Internal("invalid VPC tunnel token encoding".into())
                })?;
                if token.is_empty() {
                    return Err(AgentError::Internal("empty VPC tunnel token".into()));
                }
                Ok(TunnelConfig {
                    token: TunnelToken::new(token.to_owned()),
                })
            })
            .transpose()?;
        gateways.push(GatewayConfig {
            gateway_id: ResourceId::from_uuid(gateway_id),
            vpc_id: ResourceId::from_uuid(vpc_id),
            ct_vmid,
            dns_domain: format!("{vpc_name}.internal"),
            dhcp_mtu: VPC_MTU,
            reservations: reservations_for_vpc(pool, vpc_id).await?,
            tunnel,
            tailscale: tailscale_for_gateway(
                state,
                secrets,
                &GatewayPlacement {
                    gateway_id,
                    host_id,
                    vmid,
                },
            )
            .await?,
        });
    }
    Ok(gateways)
}

/// The DHCP reservations of one VPC: every VM whose subnet belongs to the VPC
/// and that has an address and a MAC, ordered by address. `hostname` is the
/// VM's resource name, so the VM is `<hostname>.<vpc>.internal` (ARC-09).
async fn reservations_for_vpc(
    pool: &PgPool,
    vpc_id: Uuid,
) -> Result<Vec<DhcpReservation>, AgentError> {
    let vms: Vec<(Uuid, String, String, String)> = sqlx::query_as(
        "select vm.id, vm.mac_address::text, host(vm.private_ip), r.name \
         from virtual_machines vm \
         join subnets s on s.id = vm.subnet_id \
         join resources r on r.id = vm.id \
         where s.vpc_id = $1 and vm.private_ip is not null and vm.mac_address is not null \
         order by vm.private_ip",
    )
    .bind(vpc_id)
    .fetch_all(pool)
    .await?;

    let mut reservations = Vec::with_capacity(vms.len());
    for (vm_id, mac, private_ip, name) in vms {
        let address = Ipv4Addr::from_str(&private_ip).map_err(|e| {
            AgentError::Internal(format!("vm {vm_id} has address {private_ip:?}: {e}"))
        })?;
        reservations.push(DhcpReservation {
            vm_id: ResourceId::from_uuid(vm_id),
            mac_address: mac,
            address,
            hostname: name,
        });
    }
    Ok(reservations)
}

// A lost config response can be retried on this API process until the key expires.
type KeyScope = (Uuid, Uuid, Uuid, i32);

#[derive(Clone, Default)]
pub(crate) struct GatewayKeys(Arc<Mutex<HashMap<KeyScope, CachedKey>>>);

struct CachedKey {
    key: TailscaleAuthKey,
    expires: OffsetDateTime,
}

impl GatewayKeys {
    async fn expire(&self) {
        let now = OffsetDateTime::now_utc();
        self.0.lock().await.retain(|_, entry| entry.expires > now);
    }
}

#[derive(sqlx::FromRow)]
struct TailscaleEnrollment {
    node: Uuid,
    checkpoint: Option<String>,
    tag: String,
    device_id: Option<String>,
    routes: Vec<String>,
}

async fn enrollment(
    pool: &PgPool,
    gateway: &GatewayPlacement,
) -> Result<Option<TailscaleEnrollment>, sqlx::Error> {
    sqlx::query_as(
        "select t.id as node, t.ts_hostname as checkpoint, c.device_tag as tag,
                t.ts_device_id as device_id,
                array(select s.cidr::text from subnets s join resources r on r.id = s.id
                      where s.vpc_id = t.vpc_id and r.deleting_at is null order by s.cidr) as routes
         from tailscale_nodes t join tailscale_connections c on c.id = t.connection_id
         join resources r on r.id = t.id
         join vpc_gateways g on g.vpc_id = t.vpc_id
         join resources gr on gr.id = g.id
         join resources v on v.id = g.vpc_id
         where g.id = $1 and g.host_id = $2 and g.ct_vmid = $3 and t.node_type = 'network'
           and gr.phase = 'ready' and gr.deleting_at is null
           and r.deleting_at is null and v.deleting_at is null",
    )
    .bind(gateway.gateway_id)
    .bind(gateway.host_id)
    .bind(gateway.vmid)
    .fetch_optional(pool)
    .await
}

async fn tailscale_for_gateway(
    state: &AppState,
    secrets: &SecretStore,
    gateway: &GatewayPlacement,
) -> Result<Option<TailscaleConfig>, AgentError> {
    let pool = state.db().pool();
    let Some(mut node) = enrollment(pool, gateway).await? else {
        return Ok(None);
    };
    let scope = (node.node, gateway.gateway_id, gateway.host_id, gateway.vmid);
    if node.checkpoint.is_none() && node.device_id.is_none() && !state.cluster_read_only() {
        match gateway_auth_key(
            pool,
            secrets,
            state.tailscale_api_base(),
            node.node,
            gateway,
        )
        .await
        {
            Ok(Some(key)) => {
                state.gateway_keys.0.lock().await.insert(
                    scope,
                    CachedKey {
                        key: TailscaleAuthKey::new(key.key),
                        expires: key.expires,
                    },
                );
            }
            Ok(None) => {}
            Err(reason) => {
                tracing::warn!(node_id = %node.node, reason, "gateway Tailscale enrollment pending")
            }
        }
        // Recheck placement and use the latest routes after the tailnet request.
        let Some(current) = enrollment(pool, gateway)
            .await?
            .filter(|now| now.node == node.node)
        else {
            state.gateway_keys.0.lock().await.remove(&scope);
            return Ok(None);
        };
        node = current;
    }
    let hostname = format!("nephos-{}", node.node.simple());
    if node.checkpoint.as_deref() != Some(hostname.as_str()) {
        return Ok(None);
    }
    let mut keys = state.gateway_keys.0.lock().await;
    let auth_key = if node.device_id.is_some() {
        keys.remove(&scope);
        None
    } else {
        keys.get(&scope)
            .filter(|entry| entry.expires > OffsetDateTime::now_utc())
            .map(|entry| entry.key.clone())
    };
    Ok(Some(TailscaleConfig {
        hostname,
        tag: node.tag,
        routes: node.routes,
        device_id: node.device_id,
        auth_key,
    }))
}
