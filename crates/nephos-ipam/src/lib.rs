//! Allocation of /24 subnets, VPC addresses, pseudo-public IPs and VMIDs.
//!
//! **Allocation is an insert** (architecture, ARC-03): every function picks
//! the lowest free value and writes it to a table with a unique constraint.
//! A unique violation means another worker won the race, so the function
//! picks again. No lock is held, and nothing here talks to Proxmox.
//!
//! Every function takes a `&PgPool` and commits on its own (a retry after a
//! unique violation cannot run inside a caller's transaction, which Postgres
//! would have aborted). Calls are retry-safe: allocating for an owner that
//! already holds a value returns that value, and every release is a no-op
//! when nothing is held.
//!
//! The caller creates the owning `resources` row (and the subtype's other
//! parents) first, as the foreign keys require.

mod error;

pub use error::{Error, Result};

use std::net::Ipv4Addr;

use sqlx::PgPool;
use sqlx::types::ipnet::{IpNet, Ipv4Net};
use uuid::Uuid;

/// The default VPC range (NET-02).
pub const DEFAULT_VPC_RANGE: Ipv4Net = Ipv4Net::new_assert(Ipv4Addr::new(172, 16, 0, 0), 16);
/// The first /24s of the range that are never allocated (NET-09).
pub const RESERVED_SUBNETS: u8 = 4;
/// The first VMID Nephos hands out unless `proxmox_connections.vmid_min` says otherwise.
pub const DEFAULT_VMID_MIN: i32 = 10_000;

/// Retries after losing a race. 20 writers need at most 19; this leaves room.
const MAX_ATTEMPTS: usize = 512;

/// What a VMID is for; the VMs, gateways, templates and caches share one ID
/// space (ISO-01).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VmidPurpose {
    Vm,
    Gateway,
    Template,
    Cache,
}

impl VmidPurpose {
    fn as_str(self) -> &'static str {
        match self {
            Self::Vm => "vm",
            Self::Gateway => "gateway",
            Self::Template => "template",
            Self::Cache => "cache",
        }
    }
}

/// The new subnet's identity; its /24 is chosen by [`allocate_subnet`].
#[derive(Debug, Clone)]
pub struct NewSubnet<'a> {
    /// Same value as `resources.id`; also the idempotency key.
    pub id: Uuid,
    pub vpc_id: Uuid,
    pub vni: i32,
    pub vnet_id: &'a str,
}

/// One /24 of the range as the address map shows it (NET-10).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubnetState {
    Reserved,
    Free,
    Used { project: String, subnet: String },
}

/// One row of the address map: the third octet and its state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MapEntry {
    pub octet: u8,
    pub state: SubnetState,
}

fn check_range(range: Ipv4Net) -> Result<()> {
    if range.prefix_len() == 16 && range.network() == range.addr() {
        Ok(())
    } else {
        Err(Error::InvalidRange(range.to_string()))
    }
}

/// Whether `e` is a lost race: a unique violation (23505) or an exclusion
/// violation (23P01) on `constraint_part`.
fn lost_race(e: &sqlx::Error, constraint_part: &str) -> bool {
    e.as_database_error().is_some_and(|d| {
        matches!(d.code().as_deref(), Some("23505" | "23P01"))
            && d.constraint().is_some_and(|c| c.contains(constraint_part))
    })
}

/// Allocates the lowest free /24 of `range` (a /16) to a new subnet,
/// skipping the reserved first four (NET-02, NET-09). Returns the existing
/// /24 if `new.id` already has one.
pub async fn allocate_subnet(
    pool: &PgPool,
    range: Ipv4Net,
    new: &NewSubnet<'_>,
) -> Result<Ipv4Net> {
    check_range(range)?;
    for _ in 0..MAX_ATTEMPTS {
        if let Some(cidr) = subnet_of(pool, new.id).await? {
            return Ok(cidr);
        }
        let inserted = sqlx::query_scalar::<_, IpNet>(
            "insert into subnets (id, vpc_id, cidr, vni, vnet_id) \
             select $1, $2, c.cidr, $3, $4 \
               from (select set_masklen(network($5::cidr)::inet + n * 256, 24)::cidr as cidr, n \
                       from generate_series($6, 255) as n) as c \
              where not exists (select 1 from subnets s where s.cidr = c.cidr) \
              order by c.n limit 1 \
             returning cidr",
        )
        .bind(new.id)
        .bind(new.vpc_id)
        .bind(new.vni)
        .bind(new.vnet_id)
        .bind(IpNet::V4(range))
        .bind(i32::from(RESERVED_SUBNETS))
        .fetch_optional(pool)
        .await;
        match inserted {
            Ok(Some(cidr)) => return v4(cidr),
            Ok(None) => return Err(Error::Exhausted("subnets")),
            // Another worker took the /24 (cidr) or this same subnet (id) first.
            Err(e) if lost_race(&e, "cidr") || lost_race(&e, "pkey") => {}
            Err(e) => return Err(e.into()),
        }
    }
    Err(Error::Contended("subnets"))
}

async fn subnet_of(pool: &PgPool, id: Uuid) -> Result<Option<Ipv4Net>> {
    sqlx::query_scalar::<_, IpNet>("select cidr from subnets where id = $1")
        .bind(id)
        .fetch_optional(pool)
        .await?
        .map(v4)
        .transpose()
}

fn v4(net: IpNet) -> Result<Ipv4Net> {
    match net {
        IpNet::V4(n) => Ok(n),
        IpNet::V6(_) => Err(sqlx::Error::Decode("expected an IPv4 subnet".into()).into()),
    }
}

/// Frees a subnet's /24. Returns whether a row was removed.
pub async fn release_subnet(pool: &PgPool, subnet_id: Uuid) -> Result<bool> {
    let done = sqlx::query("delete from subnets where id = $1")
        .bind(subnet_id)
        .execute(pool)
        .await?;
    Ok(done.rows_affected() > 0)
}

/// The address map of `range` (NET-10): all 256 /24s as reserved, free, or
/// used (project and subnet names).
pub async fn address_map(pool: &PgPool, range: Ipv4Net) -> Result<Vec<MapEntry>> {
    check_range(range)?;
    let rows: Vec<(i32, Option<String>, Option<String>)> = sqlx::query_as(
        "select n, p.name, r.name \
           from generate_series(0, 255) as n \
           left join subnets s on s.cidr = set_masklen(network($1::cidr)::inet + n * 256, 24)::cidr \
           left join resources r on r.id = s.id \
           left join projects p on p.id = r.project_id \
          order by n",
    )
    .bind(IpNet::V4(range))
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(n, project, subnet)| {
            let octet = u8::try_from(n).unwrap_or(u8::MAX);
            let state = if octet < RESERVED_SUBNETS {
                SubnetState::Reserved
            } else {
                match (project, subnet) {
                    (Some(project), Some(subnet)) => SubnetState::Used { project, subnet },
                    _ => SubnetState::Free,
                }
            };
            MapEntry { octet, state }
        })
        .collect())
}

/// Gives a Virtual Machine the lowest free address of its subnet (NET-03):
/// `.2` to `.254`; `.0` is the network, `.1` the gateway, `.255` broadcast.
/// Returns the address it already has, if any. The VM row must exist.
pub async fn allocate_vm_address(pool: &PgPool, vm_id: Uuid) -> Result<Ipv4Addr> {
    for _ in 0..MAX_ATTEMPTS {
        let current: Option<(Option<IpNet>,)> =
            sqlx::query_as("select private_ip from virtual_machines where id = $1")
                .bind(vm_id)
                .fetch_optional(pool)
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
                   from generate_series(2, 254) as n \
                  where not exists (select 1 from virtual_machines o \
                                     where o.private_ip = set_masklen(network(s.cidr)::inet + n, 32)) \
                  order by n limit 1) c \
              where v.id = $1 and s.id = v.subnet_id and v.private_ip is null and c.ip is not null \
             returning v.private_ip",
        )
        .bind(vm_id)
        .fetch_optional(pool)
        .await;
        match taken {
            Ok(Some(Some(ip))) => return host_v4(ip.addr()),
            // No row updated: the VM is gone, was set concurrently, or the subnet is full.
            Ok(Some(None) | None) => {
                let full: bool = sqlx::query_scalar(
                    "select private_ip is null from virtual_machines where id = $1",
                )
                .bind(vm_id)
                .fetch_optional(pool)
                .await?
                .unwrap_or(false);
                if full {
                    return Err(Error::Exhausted("subnet addresses"));
                }
            }
            Err(e) if lost_race(&e, "private_ip") => {}
            Err(e) => return Err(e.into()),
        }
    }
    Err(Error::Contended("subnet addresses"))
}

fn host_v4(ip: std::net::IpAddr) -> Result<Ipv4Addr> {
    match ip {
        std::net::IpAddr::V4(v4) => Ok(v4),
        std::net::IpAddr::V6(_) => Err(Error::InvalidRange(ip.to_string())),
    }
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

/// Allocates the lowest free VMID at or above `min` (ISO-01). `min` below
/// [`DEFAULT_VMID_MIN`] is refused so Nephos never touches VMIDs under 10000. The table has
/// no owner column, so the caller must store the result on its own row
/// (`virtual_machines.vmid`, `vpc_gateways.ct_vmid`) before using it, and
/// reuse that stored value on a retry rather than allocating again.
pub async fn allocate_vmid(pool: &PgPool, purpose: VmidPurpose, min: i32) -> Result<i32> {
    if min < DEFAULT_VMID_MIN {
        return Err(Error::InvalidVmidMin(min));
    }
    for _ in 0..MAX_ATTEMPTS {
        let inserted = sqlx::query_scalar::<_, i32>(
            "insert into vmids (vmid, purpose) \
             select c, $2::vmid_purpose \
               from (select $1::int as c union all select vmid + 1 from vmids where vmid >= $1) as t \
              where not exists (select 1 from vmids x where x.vmid = t.c) \
              order by c limit 1 \
             returning vmid",
        )
        .bind(min)
        .bind(purpose.as_str())
        .fetch_one(pool)
        .await;
        match inserted {
            Ok(vmid) => return Ok(vmid),
            Err(e) if lost_race(&e, "vmids") => {}
            Err(e) => return Err(e.into()),
        }
    }
    Err(Error::Contended("vmids"))
}

/// Frees a VMID. Returns whether it was allocated. Refused by the database
/// while a VM or gateway still references it.
pub async fn release_vmid(pool: &PgPool, vmid: i32) -> Result<bool> {
    let done = sqlx::query("delete from vmids where vmid = $1")
        .bind(vmid)
        .execute(pool)
        .await?;
    Ok(done.rows_affected() > 0)
}

/// Allocates the lowest free address of pool `pool_id`'s range, minus its
/// exclusions, to the IP resource `ip_id` (IP-01). The address stays with
/// the resource until it is deleted (IP-04). Returns the existing address if
/// `ip_id` already has one.
pub async fn allocate_pool_address(pool: &PgPool, pool_id: Uuid, ip_id: Uuid) -> Result<Ipv4Addr> {
    for _ in 0..MAX_ATTEMPTS {
        let current: Option<IpNet> =
            sqlx::query_scalar("select address from pseudo_public_ips where id = $1")
                .bind(ip_id)
                .fetch_optional(pool)
                .await?;
        if let Some(ip) = current {
            return host_v4(ip.addr());
        }
        let inserted = sqlx::query_scalar::<_, IpNet>(
            "insert into pseudo_public_ips (id, pool_id, address) \
             select $1, p.id, set_masklen(p.range_start + n, 32) \
               from ip_pools p, generate_series(0, p.range_end - p.range_start) as n \
              where p.id = $2 and p.enabled \
                and not exists (select 1 from pseudo_public_ips i \
                                 where i.address = set_masklen(p.range_start + n, 32)) \
                and not exists (select 1 from ip_pool_exclusions x \
                                 where x.pool_id = p.id and x.address = set_masklen(p.range_start + n, 32)) \
              order by n limit 1 \
             returning address",
        )
        .bind(ip_id)
        .bind(pool_id)
        .fetch_optional(pool)
        .await;
        match inserted {
            Ok(Some(ip)) => return host_v4(ip.addr()),
            Ok(None) => {
                let exists: bool = sqlx::query_scalar(
                    "select exists (select 1 from ip_pools where id = $1 and enabled)",
                )
                .bind(pool_id)
                .fetch_one(pool)
                .await?;
                return Err(if exists {
                    Error::Exhausted("pool addresses")
                } else {
                    Error::NotFound("enabled ip pool")
                });
            }
            Err(e) if lost_race(&e, "address") || lost_race(&e, "pkey") => {}
            Err(e) => return Err(e.into()),
        }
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

#[cfg(test)]
mod tests;
