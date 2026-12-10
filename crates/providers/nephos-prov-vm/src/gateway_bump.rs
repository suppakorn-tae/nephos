//! Bumps the gateway host's config version when a VM's address changes.

use std::net::Ipv4Addr;

use nephos_ipam::Error as IpamError;
use nephos_store::gateways;
use sqlx::{PgConnection, PgPool};
use tracing::warn;
use uuid::Uuid;

use crate::error::{Error, Result};

/// Reserve the DHCP address and publish the gateway version in one commit.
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
        if current_host.flatten() != host
            || (current_host.is_none() && lock_vpc_and_check_gateway(&mut tx, subnet_id).await?)
        {
            tx.rollback().await?;
            continue;
        }
        let had_address: bool = sqlx::query_scalar(
            "select private_ip is not null from virtual_machines where id = $1 for no key update",
        )
        .bind(vm_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(Error::RowMissing(vm_id))?;
        let ip = match nephos_ipam::allocate_vm_address_in(&mut tx, vm_id).await {
            Ok(ip) => ip,
            Err(IpamError::Contended(_)) => {
                tx.rollback().await?;
                continue;
            }
            Err(error) => return Err(error.into()),
        };
        if !had_address && let Some(host) = host {
            gateways::bump_host_config(&mut *tx, host).await?;
        }
        tx.commit().await?;
        return Ok(ip);
    }
    Err(IpamError::Contended("subnet addresses").into())
}

/// When there is no gateway row to lock, block inserts at their VPC foreign
/// key check. An insert that already held KEY SHARE may commit while we wait.
async fn lock_vpc_and_check_gateway(conn: &mut PgConnection, subnet_id: Uuid) -> Result<bool> {
    let vpc_id: Uuid = sqlx::query_scalar(
        "select v.id from vpcs v join subnets s on s.vpc_id = v.id
         where s.id = $1 for update of v",
    )
    .bind(subnet_id)
    .fetch_one(&mut *conn)
    .await?;
    // Use a fresh snapshot and take no gateway or host lock here. If the
    // gateway appeared, the caller releases the VPC before trying host-first.
    Ok(
        sqlx::query_scalar("select exists (select 1 from vpc_gateways where vpc_id = $1)")
            .bind(vpc_id)
            .fetch_one(conn)
            .await?,
    )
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
