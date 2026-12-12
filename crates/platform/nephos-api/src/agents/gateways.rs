//! The gateway section of a host's desired config (AD-06).

use std::net::Ipv4Addr;
use std::str::FromStr as _;

use nephos_core::ResourceId;
use nephos_proto::{
    DhcpReservation, GatewayConfig, TailscaleAuthKey, TailscaleConfig, TunnelConfig, TunnelToken,
    VPC_MTU,
};
use nephos_store::{secrets::SecretStore, tailscale, vpc_tunnel};
use sqlx::PgPool;
use uuid::Uuid;

use super::AgentError;

/// Every gateway placed on `host_id` that has a container (AD-06, NET-11),
/// with the DHCP reservations of its VPC: every VM that has an address, in
/// address order. The gateway's own leg (`.2`, #246) is never a VM address,
/// so no reservation can collide with it.
pub(super) async fn gateways_for_host(
    pool: &PgPool,
    host_id: Uuid,
    secrets: Option<&SecretStore>,
) -> Result<Vec<GatewayConfig>, AgentError> {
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
        let secrets = secrets.ok_or(AgentError::Unavailable("secret store unavailable"))?;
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
            tailscale: tailscale_for_gateway(pool, secrets, gateway_id, host_id, vmid).await?,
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

#[derive(sqlx::FromRow)]
struct TailscaleEnrollment {
    node: Uuid,
    hostname: String,
    tag: String,
    device_id: Option<String>,
    routes: Vec<String>,
}

/// Read the enrollment, key and routes from one snapshot while the worker may
/// be recording a device and deleting its spent key.
async fn tailscale_for_gateway(
    pool: &PgPool,
    secrets: &SecretStore,
    gateway_id: Uuid,
    host_id: Uuid,
    vmid: i32,
) -> Result<Option<TailscaleConfig>, AgentError> {
    let mut tx = pool.begin().await?;
    sqlx::query("set transaction isolation level repeatable read read only")
        .execute(&mut *tx)
        .await?;
    let enrollment: Option<TailscaleEnrollment> = sqlx::query_as(
        "select t.id as node, t.ts_hostname as hostname, c.device_tag as tag,
                t.ts_device_id as device_id,
                array(select s.cidr::text from subnets s join resources r on r.id = s.id
                      where s.vpc_id = t.vpc_id and r.deleting_at is null order by s.cidr) as routes
         from tailscale_nodes t join tailscale_connections c on c.id = t.connection_id
         join resources r on r.id = t.id
         join vpc_gateways g on g.vpc_id = t.vpc_id
         where g.id = $1 and g.host_id = $2 and g.ct_vmid = $3 and t.node_type = 'network' and t.ts_hostname is not null
           and r.deleting_at is null",
    )
    .bind(gateway_id)
    .bind(host_id)
    .bind(vmid)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(TailscaleEnrollment {
        node,
        hostname,
        tag,
        device_id,
        routes,
    }) = enrollment
    else {
        return Ok(None);
    };
    let auth_key = if device_id.is_none() {
        tailscale::gateway::gateway_key(&mut tx, secrets, node)
            .await
            .map_err(|_| AgentError::Internal("could not read gateway Tailscale key".into()))?
            .map(|key| {
                let text = std::str::from_utf8(key.expose()).map_err(|_| {
                    AgentError::Internal("invalid gateway Tailscale key encoding".into())
                })?;
                Ok::<_, AgentError>(TailscaleAuthKey::new(text.to_owned()))
            })
            .transpose()?
    } else {
        None
    };
    tx.commit().await?;
    Ok(Some(TailscaleConfig {
        hostname,
        tag,
        routes,
        device_id,
        auth_key,
    }))
}
