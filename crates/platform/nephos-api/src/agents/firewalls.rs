//! The cluster-wide VPC firewall section of per-host desired config.

use std::net::Ipv4Addr;

use nephos_core::ResourceId;
use nephos_proto::{FirewallAction, FirewallProtocol, VpcFirewall, VpcFirewallRule};
use nephos_store::vpc_firewall::{self, Action, Protocol, Rule};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use super::AgentError;

/// Read a revision and its policy from the same committed state.
pub(super) async fn desired(
    pool: &PgPool,
    host_id: Uuid,
    fingerprint: &str,
) -> Result<(i64, Option<Vec<VpcFirewall>>), AgentError> {
    let mut tx = pool.begin().await?;
    sqlx::query("set transaction isolation level repeatable read read only")
        .execute(&mut *tx)
        .await?;
    let (version, supports_firewall): (i64, bool) = sqlx::query_as(
        "select config_version, agent_vpc_firewall from hosts
         where id = $1 and agent_cert_fingerprint = $2",
    )
    .bind(host_id)
    .bind(fingerprint)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(AgentError::Unauthenticated)?;
    let vpc_firewalls = if supports_firewall {
        Some(snapshot(&mut tx).await?)
    } else {
        None
    };
    tx.commit().await?;
    Ok((version, vpc_firewalls))
}

async fn snapshot(conn: &mut PgConnection) -> Result<Vec<VpcFirewall>, AgentError> {
    // The VPC provider leaves ZoneSpec.nodes empty. Proxmox therefore installs
    // each zone and its VNets cluster-wide, including both exit nodes.
    let placements: Vec<(Uuid, String, Vec<String>, Vec<String>)> = sqlx::query_as(
        "select v.id, v.sdn_zone, array_agg(host(s.cidr) order by s.cidr),
                array_agg(s.vnet_id order by s.vnet_id)
         from vpcs v join subnets s on s.vpc_id = v.id
         group by v.id order by v.id",
    )
    .fetch_all(&mut *conn)
    .await?;

    let mut snapshot = Vec::with_capacity(placements.len());
    for (id, zone, subnets, mut interfaces) in placements {
        let subnets = subnets
            .iter()
            .map(|subnet| subnet.parse::<Ipv4Addr>())
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| AgentError::Internal(format!("invalid VPC {id} subnet: {e}")))?;
        interfaces.push(format!("vrf_{zone}"));
        interfaces.sort_unstable();
        let rules = vpc_firewall::get(&mut *conn, id)
            .await
            .map_err(|e| AgentError::Internal(format!("invalid VPC {id} firewall: {e}")))?;
        snapshot.push(VpcFirewall {
            vpc_id: ResourceId::from_uuid(id),
            subnets,
            interfaces,
            inbound: rules.inbound.into_iter().map(wire_rule).collect(),
            outbound: rules.outbound.into_iter().map(wire_rule).collect(),
        });
    }
    Ok(snapshot)
}

fn wire_rule(rule: Rule) -> VpcFirewallRule {
    VpcFirewallRule {
        action: match rule.action {
            Action::Accept => FirewallAction::Accept,
            Action::Drop => FirewallAction::Drop,
            Action::Reject => FirewallAction::Reject,
        },
        protocol: match rule.protocol {
            Protocol::Any => FirewallProtocol::Any,
            Protocol::Tcp => FirewallProtocol::Tcp,
            Protocol::Udp => FirewallProtocol::Udp,
            Protocol::Icmp => FirewallProtocol::Icmp,
        },
        peer_cidr: rule.peer_cidr,
        port_range: rule.port_range,
    }
}
