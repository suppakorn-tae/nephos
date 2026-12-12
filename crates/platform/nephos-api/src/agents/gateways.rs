//! The gateway section of a host's desired config (AD-06).

use std::net::Ipv4Addr;
use std::str::FromStr as _;

use nephos_core::ResourceId;
use nephos_proto::{DhcpReservation, GatewayConfig, TunnelConfig, TunnelToken, VPC_MTU};
use nephos_store::{secrets::SecretStore, vpc_tunnel};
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
    for (gateway_id, vpc_id, ct_vmid, vpc_name) in placed {
        let ct_vmid = u32::try_from(ct_vmid).map_err(|_| {
            AgentError::Internal(format!("gateway {gateway_id} has vmid {ct_vmid}"))
        })?;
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
