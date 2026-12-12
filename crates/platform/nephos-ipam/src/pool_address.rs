//! Sticky pseudo-public address allocation and release.

use std::net::Ipv4Addr;

use sqlx::types::ipnet::IpNet;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::{Error, MAX_ATTEMPTS, Result, host_v4};

// The picker scans held and excluded addresses and finds the first gap.
// The unique constraints arbitrate races, including between overlapping pools.
const ALLOCATE: &str = "with held as (
     select address from pseudo_public_ips where id = $1
 ),
  bounds as (
     select p.id, p.range_start, p.range_end
       from ip_pools p
      where p.id = $2 and p.enabled
 ),
  taken as (
     select b.id, i.address
       from bounds b join pseudo_public_ips i
        on i.address between b.range_start and b.range_end
     union
     select b.id, x.address
       from bounds b join ip_pool_exclusions x
        on x.pool_id = b.id and x.address between b.range_start and b.range_end
 ),
  runs as (
     select t.id, t.address,
        lead(t.address) over (partition by t.id order by t.address) as nxt
       from taken t
 ),
  free as (
     select b.id,
        case
          when not exists (select 1 from taken t
                            where t.id = b.id and t.address = b.range_start)
            then b.range_start
          else (select min(r.address + 1) from runs r
                  where r.id = b.id and (r.nxt is null or r.nxt - r.address > 1)
                    and r.address + 1 <= b.range_end)
        end as address
       from bounds b
 ),
  allocated as (
     insert into pseudo_public_ips (id, pool_id, address)
     select $1, f.id, f.address
       from free f
      where f.address is not null and not exists (select from held)
     on conflict do nothing
     returning address
 )
 select coalesce((select address from held), (select address from allocated)),
        exists (select from free where address is not null),
        exists (select from bounds)";

/// Allocates the lowest free, non-excluded address in an enabled pool.
/// Returns the held address on retry. The address stays held until release.
pub async fn allocate_pool_address(pool: &PgPool, pool_id: Uuid, ip_id: Uuid) -> Result<Ipv4Addr> {
    let mut conn = pool.acquire().await?;
    allocate_pool_address_in(&mut conn, pool_id, ip_id).await
}

/// Allocates on the caller's connection. Inside a read-committed transaction,
/// the address commits or rolls back with the caller's resource row.
pub async fn allocate_pool_address_in(
    conn: &mut PgConnection,
    pool_id: Uuid,
    ip_id: Uuid,
) -> Result<Ipv4Addr> {
    for _ in 0..MAX_ATTEMPTS {
        let (address, candidate, enabled): (Option<IpNet>, bool, bool) = sqlx::query_as(ALLOCATE)
            .bind(ip_id)
            .bind(pool_id)
            .fetch_one(&mut *conn)
            .await?;
        if let Some(ip) = address {
            return host_v4(ip.addr());
        }
        if !enabled {
            return Err(Error::NotFound("enabled ip pool"));
        }
        if !candidate {
            return Err(Error::Exhausted("pool addresses"));
        }
        // ON CONFLICT leaves the caller's transaction usable. A new statement
        // sees the winner's address and can select the next free one.
    }
    Err(Error::Contended("pool addresses"))
}

/// Frees a pseudo-public address (when the IP is deleted). Returns whether
/// one was held.
pub async fn release_pool_address(pool: &PgPool, ip_id: Uuid) -> Result<bool> {
    let done = sqlx::query("delete from pseudo_public_ips where id = $1")
        .bind(ip_id)
        .execute(pool)
        .await?;
    Ok(done.rows_affected() > 0)
}
