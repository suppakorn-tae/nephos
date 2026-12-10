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
    let mut conn = pool.acquire().await?;
    allocate_address(&mut conn, vm_id, true).await
}

/// Reserves a VM address using the same rules as [`allocate_vm_address`].
/// With a caller-owned transaction, the reservation commits or rolls back
/// with the caller's other writes. On [`Error::Contended`], roll back the
/// transaction before retrying, as a uniqueness violation may have aborted it.
pub async fn allocate_vm_address_in(conn: &mut PgConnection, vm_id: Uuid) -> Result<Ipv4Addr> {
    allocate_address(conn, vm_id, false).await
}

async fn allocate_address(
    conn: &mut PgConnection,
    vm_id: Uuid,
    retry_conflicts: bool,
) -> Result<Ipv4Addr> {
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
            // Pool statements autocommit, so a lost race consumes one pass
            // just like a no-row retry and can safely reuse the connection.
            Err(e) if lost_race(&e, "private_ip") => {
                if !retry_conflicts {
                    return Err(Error::Contended("subnet addresses"));
                }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DEFAULT_VPC_RANGE, NewSubnet, allocate_subnet, tests::setup};

    #[tokio::test]
    async fn pool_allocation_shares_one_budget_for_both_kinds_of_race() {
        let Some((test, seed_pool)) = setup().await else {
            return;
        };
        allocate_subnet(
            &seed_pool,
            DEFAULT_VPC_RANGE,
            &NewSubnet {
                id: Uuid::now_v7(),
                vpc_id: Uuid::now_v7(),
                vni: 1001,
                vnet_id: "vmretry",
            },
        )
        .await
        .unwrap();
        // Emulate a competing allocation that lands after the initial read
        // and is released before the next pass. Inject a unique violation
        // midway through the same run. The sequence counts failed writes too.
        let pool = PgPool::connect(test.url()).await.unwrap();
        sqlx::raw_sql(
            "alter table virtual_machines rename to original_virtual_machines;
             create sequence vm_address_attempts;
             create view virtual_machines as
             select '00000000-0000-0000-0000-000000000000'::uuid as id,
                    s.id as subnet_id,
                    case when current_query() like 'select private_ip is null%'
                         then '172.16.4.3/32'::inet end as private_ip
             from subnets s;
             create function race_vm_address() returns trigger language plpgsql as $$
             declare attempt bigint := nextval('vm_address_attempts');
             begin
               if attempt = 256 then
                 raise unique_violation using constraint = 'virtual_machines_private_ip_key';
               end if;
               if attempt <= 512 then
                 return null;
               end if;
               return new;
             end
             $$;
             create trigger race_vm_address instead of update on virtual_machines
             for each row execute function race_vm_address();",
        )
        .execute(&pool)
        .await
        .unwrap();

        let result = allocate_vm_address(&pool, Uuid::nil()).await;
        let attempts: i64 = sqlx::query_scalar("select last_value from vm_address_attempts")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(attempts, i64::try_from(MAX_ATTEMPTS).unwrap(), "{result:?}");
        assert!(matches!(result, Err(Error::Contended("subnet addresses"))));
    }
}
