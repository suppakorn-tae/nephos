//! The 1:1 NAT sections of an exit node's desired config (#734): attached
//! pseudo-public addresses become ARP probes, NAT pairs and keepalived VIPs
//! through the pure `nephos-prov-ip` builders.

use std::net::{IpAddr, Ipv4Addr};
use std::str::FromStr as _;

use ipnet::Ipv4Net;
use nephos_proto::{ArpProbeResult, ArpProbeTarget, KeepalivedInstance, NatRule};
use sqlx::types::ipnet::IpNet;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use super::AgentError;

/// The three config sections this feature fills.
pub(super) struct NatSections {
    /// One `OneToOne` rule per publishable address.
    pub nat_rules: Vec<NatRule>,
    /// One probe per attached address that was never probed.
    pub arp_probes: Vec<ArpProbeTarget>,
    /// One VRRP instance per pool that holds a publishable address.
    pub keepalived_instances: Vec<KeepalivedInstance>,
}

/// Builds the sections for one host, from the rows of its own snapshot.
/// A host that is not an exit node (`exit_priority` null) gets empty
/// sections; a row that cannot be published fails the request instead of
/// being dropped, so the agent keeps its last good config. Call this inside
/// the config transaction so one snapshot feeds all three sections.
pub(super) async fn sections(
    conn: &mut PgConnection,
    exit_priority: Option<i16>,
) -> Result<NatSections, AgentError> {
    let Some(exit_priority) = exit_priority else {
        return Ok(NatSections {
            nat_rules: Vec::new(),
            arp_probes: Vec::new(),
            keepalived_instances: Vec::new(),
        });
    };
    let rows = load_rows(conn).await?;
    Ok(NatSections {
        nat_rules: nephos_prov_ip::pairs(&rows)
            .map_err(|e| AgentError::Internal(e.to_string()))?
            .into_iter()
            .map(NatRule::OneToOne)
            .collect(),
        arp_probes: nephos_prov_ip::probes(&rows)
            .map_err(|e| AgentError::Internal(e.to_string()))?,
        keepalived_instances: nephos_prov_ip::instances(&rows, exit_priority)
            .map_err(|e| AgentError::Internal(e.to_string()))?,
    })
}

/// One `pseudo_public_ips` row with its pool and, for an attached row, the
/// Virtual Machine, its address and the owning VPC data.
#[derive(sqlx::FromRow)]
struct Row {
    id: Uuid,
    address: String,
    vm_id: Option<Uuid>,
    private_ip: Option<String>,
    probed: bool,
    conflict: bool,
    pool_id: Uuid,
    pool_subnet: IpNet,
    pool_gateway: IpAddr,
    pool_vlan_id: Option<i16>,
    vpc_id: Option<Uuid>,
    vrf_vni: Option<i32>,
    vpc_subnets: Vec<String>,
}

/// Loads every pseudo-public IP with the pool, Virtual Machine and VPC data
/// the builders need. Detached rows are loaded too; the builders exclude them.
async fn load_rows(conn: &mut PgConnection) -> Result<Vec<nephos_prov_ip::AddressRow>, AgentError> {
    let rows: Vec<Row> = sqlx::query_as(
        "select i.id,
                host(i.address) as address,
                i.vm_id,
                host(vm.private_ip) as private_ip,
                i.arp_checked_at is not null as probed,
                i.conflict,
                p.id as pool_id,
                p.subnet as pool_subnet,
                p.gateway as pool_gateway,
                p.vlan_id as pool_vlan_id,
                s.vpc_id,
                v.vrf_vni,
                coalesce((select array_agg(x.cidr::text order by x.cidr)
                            from subnets x where x.vpc_id = s.vpc_id), '{}') as vpc_subnets
           from pseudo_public_ips i
           join ip_pools p on p.id = i.pool_id
           left join virtual_machines vm on vm.id = i.vm_id
           left join subnets s on s.id = vm.subnet_id
           left join vpcs v on v.id = s.vpc_id
          order by i.address",
    )
    .fetch_all(&mut *conn)
    .await?;
    rows.into_iter().map(address_row).collect()
}

fn address_row(row: Row) -> Result<nephos_prov_ip::AddressRow, AgentError> {
    let address = ipv4(&row.address, format!("pseudo-public IP {}", row.id))?;
    let private_address = row
        .private_ip
        .as_deref()
        .map(|ip| {
            ipv4(
                ip,
                format!("Virtual Machine of pseudo-public IP {}", row.id),
            )
        })
        .transpose()?;
    let IpNet::V4(pool_subnet) = row.pool_subnet else {
        return Err(AgentError::Internal(format!(
            "IP pool {} has a non-IPv4 subnet",
            row.pool_id
        )));
    };
    let IpAddr::V4(pool_gateway) = row.pool_gateway else {
        return Err(AgentError::Internal(format!(
            "IP pool {} has a non-IPv4 gateway",
            row.pool_id
        )));
    };
    let mut vpc_subnets = Vec::with_capacity(row.vpc_subnets.len());
    for cidr in &row.vpc_subnets {
        let net = cidr
            .parse::<Ipv4Net>()
            .map_err(|e| AgentError::Internal(format!("VPC subnet {cidr:?}: {e}")))?;
        vpc_subnets.push(net.network());
    }
    Ok(nephos_prov_ip::AddressRow {
        ip_id: row.id,
        address,
        vm_id: row.vm_id,
        private_address,
        probed: row.probed,
        conflict: row.conflict,
        vpc_id: row.vpc_id,
        // A missing or negative VNI becomes None and fails closed in the builder.
        vrf_id: row.vrf_vni.and_then(|vni| u32::try_from(vni).ok()),
        vpc_subnets,
        pool: nephos_prov_ip::PoolRow {
            id: row.pool_id,
            subnet: pool_subnet,
            gateway: pool_gateway,
            vlan_id: row.pool_vlan_id.and_then(|vlan| u16::try_from(vlan).ok()),
        },
    })
}

fn ipv4(text: &str, what: String) -> Result<Ipv4Addr, AgentError> {
    Ipv4Addr::from_str(text)
        .map_err(|e| AgentError::Internal(format!("{what} has address {text:?}: {e}")))
}

/// Stores every ARP probe result on its address row (IP-06): `conflict` and
/// `arp_checked_at` decide the next config. Unknown or detached ids are
/// ignored, and a report from a host that is not an exit node never reaches
/// this table. A result never publishes anything by itself — only the next
/// config does.
pub(super) async fn record_probe_results(
    pool: &PgPool,
    host_id: Uuid,
    results: &[ArpProbeResult],
) -> Result<(), AgentError> {
    if results.is_empty() {
        return Ok(());
    }
    let is_exit: bool =
        sqlx::query_scalar("select exit_priority is not null from hosts where id = $1")
            .bind(host_id)
            .fetch_one(pool)
            .await?;
    if !is_exit {
        tracing::warn!(
            %host_id,
            count = results.len(),
            "ignoring ARP probe results from a host that is not an exit node"
        );
        return Ok(());
    }
    for result in results {
        sqlx::query(
            "update pseudo_public_ips set conflict = $2, arp_checked_at = now() \
             where id = $1 and vm_id is not null",
        )
        .bind(result.ip_id.as_uuid())
        .bind(result.conflict)
        .execute(pool)
        .await?;
    }
    Ok(())
}
