//! Bumps the gateway host's config version when a VM's address changes.

use std::net::{IpAddr, Ipv4Addr};

use ipnet::IpNet;
use nephos_ipam::Error as IpamError;
use nephos_store::gateways;
use sqlx::{PgConnection, PgPool};
use tracing::warn;
use uuid::Uuid;

use crate::error::{Error, Result};

/// Reserve the DHCP address and publish the gateway version in one commit.
/// The pool-only IPAM allocator cannot join this transaction.
pub(crate) async fn allocate_and_bump(
    pool: &PgPool,
    vm_id: Uuid,
    subnet_id: Uuid,
) -> Result<Ipv4Addr> {
    // Match IPAM's retry budget when concurrent allocators pick the same IP.
    for _ in 0..512 {
        let mut tx = pool.begin().await?;
        // Like placement, take the host lock before the VM lock.
        let host: Option<Uuid> = sqlx::query_scalar(
            "select h.id from hosts h
             join vpc_gateways g on g.host_id = h.id
             join subnets s on s.vpc_id = g.vpc_id
             where s.id = $1 for no key update of h",
        )
        .bind(subnet_id)
        .fetch_optional(&mut *tx)
        .await?;
        // Keep the gateway from moving between the host lookup and commit.
        let current_host: Option<Option<Uuid>> = sqlx::query_scalar(
            "select g.host_id from vpc_gateways g join subnets s on s.vpc_id = g.vpc_id
             where s.id = $1 for share of g",
        )
        .bind(subnet_id)
        .fetch_optional(&mut *tx)
        .await?;
        if current_host.flatten() != host {
            tx.rollback().await?;
            continue;
        }
        let held: Option<IpNet> = sqlx::query_scalar(
            "select private_ip from virtual_machines where id = $1 for no key update",
        )
        .bind(vm_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(Error::RowMissing(vm_id))?;
        if let Some(ip) = held {
            tx.rollback().await?;
            return ipv4(ip);
        }

        let ip = match reserve_address(&mut tx, vm_id).await {
            Ok(Some(ip)) => ipv4(ip)?,
            Ok(None) => return Err(IpamError::Exhausted("subnet addresses").into()),
            Err(error) if address_conflict(&error) => {
                tx.rollback().await?;
                continue;
            }
            Err(error) => return Err(error.into()),
        };
        if let Some(host) = host {
            gateways::bump_host_config(&mut *tx, host).await?;
        }
        tx.commit().await?;
        return Ok(ip);
    }
    Err(IpamError::Contended("subnet addresses").into())
}

/// Same lowest-free address rule as IPAM (NET-03), with the VM already locked.
async fn reserve_address(db: &mut PgConnection, vm_id: Uuid) -> sqlx::Result<Option<IpNet>> {
    sqlx::query_scalar(
        "update virtual_machines v set private_ip = c.ip
         from subnets s, lateral (
           select set_masklen(network(s.cidr)::inet + n, 32) as ip
           from generate_series(3, 254) as n
           where not exists (select 1 from virtual_machines o
                             where o.private_ip = set_masklen(network(s.cidr)::inet + n, 32))
           order by n limit 1
         ) c
         where v.id = $1 and s.id = v.subnet_id
         returning v.private_ip",
    )
    .bind(vm_id)
    .fetch_optional(db)
    .await
}

fn address_conflict(error: &sqlx::Error) -> bool {
    error.as_database_error().is_some_and(|error| {
        error.is_unique_violation() && error.constraint() == Some("virtual_machines_private_ip_key")
    })
}

fn ipv4(ip: IpNet) -> Result<Ipv4Addr> {
    match ip.addr() {
        IpAddr::V4(ip) => Ok(ip),
        IpAddr::V6(ip) => Err(IpamError::InvalidRange(ip.to_string()).into()),
    }
}

/// Bumps the config version of the host running this subnet's VPC gateway,
/// so its agent pulls the new dnsmasq config within one poll (AD-06). Call
/// it only when the address actually changed. A bump error is a warning
/// only: it never fails the VM.
pub(crate) async fn bump_gateway(pool: &PgPool, subnet_id: Uuid) {
    if let Err(e) = gateways::bump_for_subnet(pool, subnet_id).await {
        warn!(error = %e, %subnet_id, "gateway host config bump failed");
    }
}
