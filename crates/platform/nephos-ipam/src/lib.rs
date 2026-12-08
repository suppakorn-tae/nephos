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
//! The `*_in` functions are the exception: they allocate inside the
//! *caller's* transaction (issue #188), whose `resources` row is not
//! committed yet and whose subtype row's foreign key needs it. A failed
//! statement aborts that transaction, so they cannot retry: a lost race
//! surfaces as the violating error and the client retries the whole create.
//! The unique constraints stay the backstop — a duplicate VNI, zone or /24
//! is never written.
//!
//! The caller creates the owning `resources` row (and the subtype's other
//! parents) first, as the foreign keys require.
//!
//! The one exception to "allocation is an insert" is [`reap_orphan_vmid`],
//! which deletes `vmids` rows that nothing references anymore and that are
//! older than a grace period: it is how a VMID leaked by a crash between
//! `allocate_vmid` and the caller's insert comes back.

mod error;

pub use error::{Error, Result};

use std::net::Ipv4Addr;

use sqlx::types::ipnet::{IpNet, Ipv4Net};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

/// The default VPC range (NET-02).
pub const DEFAULT_VPC_RANGE: Ipv4Net = Ipv4Net::new_assert(Ipv4Addr::new(172, 16, 0, 0), 16);
/// The first /24s of the range that are never allocated (NET-09).
pub const RESERVED_SUBNETS: u8 = 4;
/// The first VMID Nephos hands out unless `proxmox_connections.vmid_min` says otherwise.
pub const DEFAULT_VMID_MIN: i32 = 10_000;
/// The first VRF VNI handed out (NET-01). VRF VNIs live in 1..=16_777_215;
/// starting at 1000 leaves room for future static assignments.
pub const VRF_VNI_BASE: i32 = 1_000;
/// The largest VNI: a 24-bit VXLAN network identifier (NET-06).
pub const VNI_MAX: i32 = 16_777_215;
/// How long an unreferenced VMID survives before [`reap_orphan_vmid`] takes
/// it back, so a caller still writing its own row is not cut off.
pub const VMID_REAPER_GRACE_MINUTES: i32 = 10;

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

/// An IPv4 address as a number: the sort order of `u32` is the numeric
/// order of addresses, which is what the /24 arithmetic below needs.
fn ipv4_u32(a: Ipv4Addr) -> u32 {
    let [a, b, c, d] = a.octets();
    (u32::from(a) << 24) | (u32::from(b) << 16) | (u32::from(c) << 8) | u32::from(d)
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
            // A caller-supplied VNI or vnet_id is already in use: not a race,
            // so report it instead of retrying.
            Err(e) if lost_race(&e, "vni") => return Err(Error::VniTaken(new.vni)),
            Err(e) if lost_race(&e, "vnet_id") => {
                return Err(Error::VnetIdTaken(new.vnet_id.to_owned()));
            }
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

/// Allocates one specific free /24 of `range` to a new subnet (NET-10),
/// instead of the lowest free one: the address map offers every free /24
/// and the caller picks one. `want` must be a /24 inside `range` and not
/// one of the reserved first four. Returns the existing /24 if `new.id`
/// already has one (a retry), the requested /24 if it is free, and
/// [`Error::SubnetTaken`] if another subnet holds it.
pub async fn allocate_subnet_at(
    pool: &PgPool,
    range: Ipv4Net,
    new: &NewSubnet<'_>,
    want: Ipv4Net,
) -> Result<Ipv4Net> {
    check_range(range)?;
    if want.prefix_len() != 24 || want.network() != want.addr() {
        return Err(Error::InvalidSubnet(want.to_string()));
    }
    let lo = ipv4_u32(range.network());
    let w = ipv4_u32(want.network());
    if w < lo || w > lo + ((1u32 << (32 - range.prefix_len())) - 1) {
        return Err(Error::SubnetOutsideRange(
            want.to_string(),
            range.to_string(),
        ));
    }
    // For an aligned /24 of a /16, (w - lo) / 256 is the offset of the
    // third octet from the range's, in 0..=255.
    let octet = u8::try_from((w - lo) / 256)
        .map_err(|_| Error::SubnetOutsideRange(want.to_string(), range.to_string()))?;
    if octet < RESERVED_SUBNETS {
        return Err(Error::SubnetReserved(octet));
    }
    for _ in 0..MAX_ATTEMPTS {
        if let Some(cidr) = subnet_of(pool, new.id).await? {
            return Ok(cidr);
        }
        let inserted = sqlx::query_scalar::<_, IpNet>(
            "insert into subnets (id, vpc_id, cidr, vni, vnet_id) \
             select $1, $2, $3::cidr, $4, $5 \
               where not exists (select 1 from subnets s where s.cidr = $3::cidr) \
              returning cidr",
        )
        .bind(new.id)
        .bind(new.vpc_id)
        .bind(IpNet::V4(want))
        .bind(new.vni)
        .bind(new.vnet_id)
        .fetch_optional(pool)
        .await;
        match inserted {
            Ok(Some(cidr)) => return v4(cidr),
            // The /24 or this same subnet appeared under us: the recheck
            // returns the held /24, or the /24 is reported as taken.
            Ok(None) => {
                if let Some(cidr) = subnet_of(pool, new.id).await? {
                    return Ok(cidr);
                }
                return Err(Error::SubnetTaken(want.to_string()));
            }
            // Another worker took the requested /24 first: not retried,
            // because the /24 stays taken.
            Err(e) if lost_race(&e, "cidr") => return Err(Error::SubnetTaken(want.to_string())),
            // Another worker wrote this same subnet first (same id).
            Err(e) if lost_race(&e, "pkey") => {}
            // A caller-supplied VNI or vnet_id is already in use: not a race.
            Err(e) if lost_race(&e, "vni") => return Err(Error::VniTaken(new.vni)),
            Err(e) if lost_race(&e, "vnet_id") => {
                return Err(Error::VnetIdTaken(new.vnet_id.to_owned()));
            }
            Err(e) => return Err(e.into()),
        }
    }
    Err(Error::Contended("subnets"))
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
    let rows: Vec<(i32, bool, Option<String>, Option<String>)> = sqlx::query_as(
        "select n, s.cidr is not null, p.name, r.name \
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
        .map(|(n, held, project, subnet)| {
            let octet = u8::try_from(n).unwrap_or(u8::MAX);
            let state = if octet < RESERVED_SUBNETS {
                SubnetState::Reserved
            } else if held {
                // A subnet row exists but the name joins are empty (only
                // possible with foreign-key checks off): show the /24 as
                // used with empty names, never as free.
                SubnetState::Used {
                    project: project.unwrap_or_default(),
                    subnet: subnet.unwrap_or_default(),
                }
            } else {
                SubnetState::Free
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
    let mut conn = pool.acquire().await?;
    release_vmid_in(&mut conn, vmid).await
}

/// [`release_vmid`] on a caller-owned connection or transaction (pass
/// `&mut *tx`), so the release commits or rolls back with the caller's other
/// writes. The one place the `vmids` delete lives.
pub async fn release_vmid_in(conn: &mut sqlx::PgConnection, vmid: i32) -> Result<bool> {
    let done = sqlx::query("delete from vmids where vmid = $1")
        .bind(vmid)
        .execute(conn)
        .await?;
    Ok(done.rows_affected() > 0)
}

/// Whether `e` is a foreign-key violation (23001 restrict or 23503): the
/// backstop for the reaper when a reference lands mid-statement.
fn lost_fk(e: &sqlx::Error) -> bool {
    e.as_database_error()
        .is_some_and(|d| matches!(d.code().as_deref(), Some("23001" | "23503")))
}

/// Takes back leaked VMIDs: no `virtual_machines`, `vpc_gateways`,
/// `image_builds` or `host_image_cache` row references them, and their
/// `allocated_at` is at least `grace_minutes` in the past, so a caller that
/// just allocated one and is about to write its own row is not cut off
/// (a crash between the two leaks one integer, and with no owner column this
/// is the only way it comes back). Referenced VMIDs are never touched — the
/// `on delete restrict` foreign keys refuse such a delete as a backstop.
/// Returns how many VMIDs were reaped.
pub async fn reap_orphan_vmid(pool: &PgPool, grace_minutes: i32) -> Result<u64> {
    if grace_minutes < 0 {
        return Err(Error::InvalidVmidGrace(grace_minutes));
    }
    for _ in 0..MAX_ATTEMPTS {
        let done = sqlx::query(
            "delete from vmids v \
             where v.allocated_at < now() - make_interval(mins => $1) \
               and not exists (select 1 from virtual_machines m where m.vmid = v.vmid) \
               and not exists (select 1 from vpc_gateways g where g.ct_vmid = v.vmid) \
               and not exists (select 1 from image_builds b where b.template_vmid = v.vmid) \
               and not exists (select 1 from host_image_cache c where c.template_vmid = v.vmid)",
        )
        .bind(grace_minutes)
        .execute(pool)
        .await;
        match done {
            Ok(rows) => return Ok(rows.rows_affected()),
            // A referencing row committed between the row-level check and
            // the delete; the statement re-checks every row, so retrying is
            // safe.
            Err(e) if lost_fk(&e) => {}
            Err(e) => return Err(e.into()),
        }
    }
    Err(Error::Contended("orphan vmids"))
}

/// Allocates the lowest free address of pool `pool_id`'s range, minus its
/// exclusions, to the IP resource `ip_id` (IP-01). The address stays with
/// the resource until it is deleted (IP-04). Returns the existing address if
/// `ip_id` already has one. The picker looks only at the held and excluded
/// addresses, not every address of the range, so it stays fast for large
/// pools.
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
            "with bounds as ( \
                 select p.id, p.range_start, p.range_end \
                   from ip_pools p \
                  where p.id = $2 and p.enabled \
             ), \
              taken as ( \
                 select b.id, i.address \
                   from bounds b join pseudo_public_ips i \
                    on i.address between b.range_start and b.range_end \
                 union \
                 select b.id, x.address \
                   from bounds b join ip_pool_exclusions x \
                    on x.pool_id = b.id and x.address between b.range_start and b.range_end \
             ), \
              runs as ( \
                 select t.id, t.address, \
                    lead(t.address) over (partition by t.id order by t.address) as nxt \
                   from taken t \
             ), \
              free as ( \
                 select b.id, \
                    case \
                      when not exists (select 1 from taken t \
                                        where t.id = b.id and t.address = b.range_start) \
                        then b.range_start \
                      else (select min(r.address + 1) from runs r \
                              where r.id = b.id and (r.nxt is null or r.nxt - r.address > 1) \
                                and r.address + 1 <= b.range_end) \
                    end as address \
                   from bounds b \
             ) \
             insert into pseudo_public_ips (id, pool_id, address) \
             select $1, f.id, f.address \
               from free f \
              where f.address is not null \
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

// --- In-transaction allocation (the API spec stores, issue #188) -----------
//
// The API writes the `vpcs`/`subnets` row in the same transaction as its
// `resources` row, so the allocation runs on the caller's connection (the
// foreign keys need the uncommitted `resources` row). See the crate docs for
// the no-retry semantics.

/// Whether `cidr` sits inside `range` (a /24 of the /16, NET-02).
#[must_use]
pub fn in_range(range: &Ipv4Net, cidr: &Ipv4Net) -> bool {
    let rlo = u32::from(range.addr());
    let rhi = rlo | (u32::MAX >> u32::from(range.prefix_len()));
    let clo = u32::from(cidr.addr());
    let chi = clo | (u32::MAX >> u32::from(cidr.prefix_len()));
    clo >= rlo && chi <= rhi
}

/// Characters for the derived part of a short SDN ID (NET-08).
const SDN_ID_HEX: &[u8] = b"0123456789abcdef";

/// The short SDN zone ID of a VPC (`nx` + 6 hex chars, NET-08): derived from
/// the random part of the UUIDv7, so the same id always proposes the same
/// zone first. Candidates slide through the random bytes until one is not in
/// `taken`; `None` when every candidate is taken (the caller reports it).
#[must_use]
pub fn derive_sdn_zone(id: Uuid, taken: &[String]) -> Option<String> {
    let bytes = id.as_bytes();
    // UUIDv7's first 6 bytes are a timestamp, so IDs generated close
    // together share them. Use the random component (bytes 8-13) instead.
    const RANDOM_BYTE_START: usize = 8;
    (0..256u32).find_map(|offset| {
        let mut derived = [0u8; 6];
        for i in 0..6 {
            derived[i] =
                SDN_ID_HEX[(bytes[(RANDOM_BYTE_START + i + offset as usize) % 16] as usize) % 16];
        }
        let candidate: String = format!(
            "nx{}",
            derived.iter().map(|&b| b as char).collect::<String>()
        );
        (!taken.contains(&candidate)).then_some(candidate)
    })
}

/// The short VNet ID of a subnet (`nx` + 6 hex chars, NET-08): the tail of
/// the UUIDv7's simple form, sliding left until a candidate is not in
/// `taken`. The same id always proposes the same first candidate, so a
/// retry derives the same VNet id (ARC-03).
#[must_use]
pub fn derive_vnet_id(id: Uuid, taken: &[String]) -> Option<String> {
    let hex = id.simple().to_string();
    (0..=10usize)
        .map(|offset| format!("nx{}", &hex[26 - offset..32 - offset]))
        .find(|c| !taken.contains(c))
}

/// Whether `vni` is already held by a subnet or a VPC's VRF (NET-06: the two
/// must not collide).
async fn vni_taken(conn: &mut PgConnection, vni: i32) -> Result<bool> {
    let taken: bool = sqlx::query_scalar(
        "select exists (select 1 from subnets s where s.vni = $1) \
               or exists (select 1 from vpcs v where v.vrf_vni = $1)",
    )
    .bind(vni)
    .fetch_one(conn)
    .await?;
    Ok(taken)
}

/// Inserts the `vpcs` row inside the caller's transaction, with the lowest
/// free VRF VNI at or above [`VRF_VNI_BASE`] (never a subnet's VNI) and the
/// caller-chosen `sdn_zone` (from [`derive_sdn_zone`]). The caller's
/// `resources` row must already exist in the same transaction (the FK
/// `(id, kind) -> resources` requires it). Returns the VNI.
///
/// Idempotent: a row that already holds `vpc_id` is adopted and its VNI
/// returned. A concurrent create that wins a race surfaces as
/// [`Error::VniTaken`]/[`Error::ZoneTaken`] (the caller's transaction is
/// aborted; the client retries the whole create).
pub async fn allocate_vpc_in(conn: &mut PgConnection, vpc_id: Uuid, sdn_zone: &str) -> Result<i32> {
    let held: Option<i32> = sqlx::query_scalar("select vrf_vni from vpcs where id = $1")
        .bind(vpc_id)
        .fetch_optional(&mut *conn)
        .await?;
    if let Some(vni) = held {
        return Ok(vni);
    }
    let vni: Option<i32> = sqlx::query_scalar(
        "select c from generate_series($1, $1 + 4095) as c \
         where not exists (select 1 from vpcs v where v.vrf_vni = c) \
           and not exists (select 1 from subnets s where s.vni = c) \
         order by c limit 1",
    )
    .bind(VRF_VNI_BASE)
    .fetch_optional(&mut *conn)
    .await?;
    let vni = vni.ok_or_else(|| Error::Exhausted("VRF VNIs"))?;
    match sqlx::query("insert into vpcs (id, kind, vrf_vni, sdn_zone) values ($1, 'vpc', $2, $3)")
        .bind(vpc_id)
        .bind(vni)
        .bind(sdn_zone)
        .execute(&mut *conn)
        .await
    {
        Ok(_) => Ok(vni),
        Err(e) if lost_race(&e, "vni") => Err(Error::VniTaken(vni)),
        Err(e) if lost_race(&e, "sdn_zone") => Err(Error::ZoneTaken(sdn_zone.to_owned())),
        Err(e) => Err(e.into()),
    }
}

/// Inserts the `subnets` row inside the caller's transaction (NET-02,
/// NET-06, NET-09, NET-10):
/// - the /24: the caller's `want` or the lowest free one of `range`,
///   skipping the reserved first four;
/// - the VNI: the caller's choice or the /24's third octet, never one a
///   subnet or a VPC's VRF already holds;
/// - the VNet id: [`derive_vnet_id`] against the held ids.
///
/// The caller's `resources` row and the VPC's `vpcs` row must already exist
/// in the same transaction (the foreign keys require them). Returns the
/// stored `(cidr, vni, vnet_id)`. Idempotent: a row that already holds
/// `subnet_id` is adopted. A lost race surfaces as [`Error::SubnetTaken`],
/// [`Error::VniTaken`] or [`Error::VnetIdTaken`].
pub async fn allocate_subnet_in(
    conn: &mut PgConnection,
    subnet_id: Uuid,
    vpc_id: Uuid,
    range: Ipv4Net,
    want: Option<Ipv4Net>,
    vni: Option<i32>,
    internet_access: bool,
) -> Result<(Ipv4Net, i32, String)> {
    check_range(range)?;
    let held: Option<(IpNet, i32, String)> =
        sqlx::query_as("select cidr, vni, vnet_id from subnets where id = $1")
            .bind(subnet_id)
            .fetch_optional(&mut *conn)
            .await?;
    if let Some((cidr, vni, vnet_id)) = held {
        return Ok((v4(cidr)?, vni, vnet_id));
    }

    let (cidr, vni) = match want {
        Some(want) => {
            if want.prefix_len() != 24 || want.network() != want.addr() {
                return Err(Error::InvalidSubnet(want.to_string()));
            }
            let octet = want.addr().octets()[2];
            if !in_range(&range, &want) {
                return Err(Error::SubnetOutsideRange(
                    want.to_string(),
                    range.to_string(),
                ));
            }
            if octet < RESERVED_SUBNETS {
                return Err(Error::SubnetReserved(octet));
            }
            let held_cidr: bool = sqlx::query_scalar(
                "select exists (select 1 from subnets s where s.cidr = $1::cidr)",
            )
            .bind(IpNet::V4(want))
            .fetch_one(&mut *conn)
            .await?;
            if held_cidr {
                return Err(Error::SubnetTaken(want.to_string()));
            }
            let vni = vni.unwrap_or_else(|| i32::from(octet));
            if vni_taken(&mut *conn, vni).await? {
                return Err(Error::VniTaken(vni));
            }
            (want, vni)
        }
        None => {
            // The lowest free /24; when the VNI is derived from the third
            // octet, a /24 whose octet is already a VNI is skipped, so the
            // derived VNI is free (NET-06).
            let row: Option<(IpNet, i32)> = sqlx::query_as(
                "select set_masklen(network($1::cidr)::inet + n * 256, 24)::cidr, n \
                   from generate_series($2, 255) as n \
                  where not exists (select 1 from subnets s \
                                     where s.cidr = set_masklen(network($1::cidr)::inet + n * 256, 24)::cidr) \
                    and ($3 = false or ( \
                          not exists (select 1 from subnets s2 where s2.vni = n) \
                          and not exists (select 1 from vpcs v where v.vrf_vni = n))) \
                  order by n limit 1",
            )
            .bind(IpNet::V4(range))
            .bind(i32::from(RESERVED_SUBNETS))
            .bind(vni.is_none())
            .fetch_optional(&mut *conn)
            .await?;
            let (cidr, octet) = match row {
                Some((c, n)) => (v4(c)?, n),
                None => return Err(Error::Exhausted("subnets")),
            };
            let vni = vni.unwrap_or(octet);
            if vni_taken(&mut *conn, vni).await? {
                return Err(Error::VniTaken(vni));
            }
            (cidr, vni)
        }
    };

    let taken: Vec<String> = sqlx::query_scalar("select vnet_id from subnets")
        .fetch_all(&mut *conn)
        .await?;
    let vnet_id = derive_vnet_id(subnet_id, &taken).ok_or_else(|| Error::Exhausted("vnet ids"))?;
    match sqlx::query(
        "insert into subnets (id, kind, vpc_id, cidr, vni, vnet_id, internet_access) \
         values ($1, 'subnet', $2, $3::cidr, $4, $5, $6)",
    )
    .bind(subnet_id)
    .bind(vpc_id)
    .bind(IpNet::V4(cidr))
    .bind(vni)
    .bind(&vnet_id)
    .bind(internet_access)
    .execute(&mut *conn)
    .await
    {
        Ok(_) => Ok((cidr, vni, vnet_id)),
        Err(e) if lost_race(&e, "vnet_id") => Err(Error::VnetIdTaken(vnet_id)),
        Err(e) if lost_race(&e, "vni") => Err(Error::VniTaken(vni)),
        Err(e) if lost_race(&e, "cidr") => Err(Error::SubnetTaken(cidr.to_string())),
        Err(e) => Err(e.into()),
    }
}

#[cfg(test)]
mod tests;
