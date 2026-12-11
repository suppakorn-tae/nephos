//! Bumps the gateway host's config version when a VM's address changes.

use std::net::Ipv4Addr;

use nephos_ipam::Error as IpamError;
use nephos_store::gateways;
use sqlx::{PgConnection, PgPool, Postgres, Transaction};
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
        let result = async {
            VmAddressReservation::lock(&mut tx, subnet_id)
                .await?
                .allocate(vm_id)
                .await
        }
        .await;
        match result {
            Ok(ip) => {
                tx.commit().await?;
                return Ok(ip);
            }
            Err(Error::Ipam(IpamError::Contended(_))) => tx.rollback().await?,
            Err(error) => return Err(error),
        }
    }
    Err(IpamError::Contended("subnet addresses").into())
}

/// Gateway locks held by the transaction reserving a VM's DHCP address.
pub struct VmAddressReservation<'tx> {
    conn: &'tx mut PgConnection,
    host: Option<Uuid>,
}

impl<'tx> VmAddressReservation<'tx> {
    /// Lock the gateway host first, then stabilize the gateway placement.
    /// Call before locking or inserting the VM row. On contention, roll back the
    /// transaction and retry so the next attempt can take the locks in order.
    pub async fn lock(tx: &'tx mut Transaction<'_, Postgres>, subnet_id: Uuid) -> Result<Self> {
        let conn = &mut **tx;
        let host: Option<Uuid> = sqlx::query_scalar(
            "select h.id from hosts h
             join vpc_gateways g on g.host_id = h.id
             join subnets s on s.vpc_id = g.vpc_id
             where s.id = $1 for no key update of h",
        )
        .bind(subnet_id)
        .fetch_optional(&mut *conn)
        .await?;
        // Keep the gateway from moving between the host lookup and commit.
        let current_host: Option<Option<Uuid>> = sqlx::query_scalar(
            "select g.host_id from vpc_gateways g join subnets s on s.vpc_id = g.vpc_id
             where s.id = $1 for share of g",
        )
        .bind(subnet_id)
        .fetch_optional(&mut *conn)
        .await?;
        if current_host.flatten() != host
            || (current_host.is_none() && lock_vpc_and_check_gateway(conn, subnet_id).await?)
        {
            return Err(IpamError::Contended("subnet addresses").into());
        }
        Ok(Self { conn, host })
    }

    /// Access the locked transaction to insert a pending VM before allocation.
    pub fn connection(&mut self) -> &mut PgConnection {
        self.conn
    }

    /// Reserve an address and bump the gateway host's version in this transaction.
    /// If the VM already has an address, return it without bumping again.
    /// On contention, roll back the transaction before retrying.
    pub async fn allocate(self, vm_id: Uuid) -> Result<Ipv4Addr> {
        let Self { conn, host } = self;
        let had_address: bool = sqlx::query_scalar(
            "select private_ip is not null from virtual_machines where id = $1 for no key update",
        )
        .bind(vm_id)
        .fetch_optional(&mut *conn)
        .await?
        .ok_or(Error::RowMissing(vm_id))?;
        let ip = nephos_ipam::allocate_vm_address_in(conn, vm_id).await?;
        if !had_address && let Some(host) = host {
            gateways::bump_host_config(conn, host).await?;
        }
        Ok(ip)
    }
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
