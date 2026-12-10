//! Allocation and release of Virtual Machine addresses (NET-03).

use std::net::Ipv4Addr;

use sqlx::types::ipnet::IpNet;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::{Error, MAX_ATTEMPTS, Result, host_v4, lost_race};

/// Gives a Virtual Machine the lowest free address of its subnet (NET-03):
/// `.3` to `.254`; `.0` network, `.1` the anycast router on every host, `.2` the VPC gateway, `.255` broadcast.
/// Returns the address it already has, if any. The VM row must exist.
pub async fn allocate_vm_address(pool: &PgPool, vm_id: Uuid) -> Result<Ipv4Addr> {
    for _ in 0..MAX_ATTEMPTS {
        let mut conn = pool.acquire().await?;
        match allocate_vm_address_in(&mut conn, vm_id).await {
            Err(Error::Contended(_)) => {}
            result => return result,
        }
    }
    Err(Error::Contended("subnet addresses"))
}

/// Reserves a VM address using the same rules as [`allocate_vm_address`].
/// With a caller-owned transaction, the reservation commits or rolls back
/// with the caller's other writes. On [`Error::Contended`], roll back the
/// transaction before retrying, as a uniqueness violation may have aborted it.
pub async fn allocate_vm_address_in(conn: &mut PgConnection, vm_id: Uuid) -> Result<Ipv4Addr> {
    for _ in 0..MAX_ATTEMPTS {
        let current: Option<(Option<IpNet>,)> =
            sqlx::query_as("select private_ip from virtual_machines where id = $1")
                .bind(vm_id)
                .fetch_optional(&mut *conn)
                .await?;
        match current {
            None => return Err(Error::NotFound("virtual machine")),
            Some((Some(ip),)) => return host_v4(ip.addr()),
            Some((None,)) => {}
        }
        // `c.ip is not null` keeps a full subnet from matching, so the row is
        // left unchanged (never set to NULL) and no row is returned.
        let taken = sqlx::query_scalar::<_, Option<IpNet>>(
            "update virtual_machines v set private_ip = c.ip \
               from subnets s, lateral ( \
                 select set_masklen(network(s.cidr)::inet + n, 32) as ip \
                   from generate_series(3, 254) as n \
                  where not exists (select 1 from virtual_machines o \
                                     where o.private_ip = set_masklen(network(s.cidr)::inet + n, 32)) \
                  order by n limit 1) c \
              where v.id = $1 and s.id = v.subnet_id and v.private_ip is null and c.ip is not null \
             returning v.private_ip",
        )
        .bind(vm_id)
        .fetch_optional(&mut *conn)
        .await;
        match taken {
            Ok(Some(Some(ip))) => return host_v4(ip.addr()),
            // No row updated: the VM is gone, was set concurrently, or the subnet is full.
            Ok(Some(None) | None) => {
                let full: bool = sqlx::query_scalar(
                    "select private_ip is null from virtual_machines where id = $1",
                )
                .bind(vm_id)
                .fetch_optional(&mut *conn)
                .await?
                .unwrap_or(false);
                if full {
                    return Err(Error::Exhausted("subnet addresses"));
                }
            }
            Err(e) if lost_race(&e, "private_ip") => {
                return Err(Error::Contended("subnet addresses"));
            }
            Err(e) => return Err(e.into()),
        }
    }
    Err(Error::Contended("subnet addresses"))
}

/// Frees a Virtual Machine's address. Returns whether one was held.
pub async fn release_vm_address(pool: &PgPool, vm_id: Uuid) -> Result<bool> {
    let done = sqlx::query(
        "update virtual_machines set private_ip = null where id = $1 and private_ip is not null",
    )
    .bind(vm_id)
    .execute(pool)
    .await?;
    Ok(done.rows_affected() > 0)
}
