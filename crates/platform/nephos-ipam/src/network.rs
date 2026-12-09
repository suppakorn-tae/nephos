//! In-transaction allocation for the API spec stores (issue #188).
//!
//! The `*_in` functions allocate inside the *caller's* transaction, whose
//! `resources` row is not committed yet and whose subtype row's foreign key
//! needs it. A failed statement aborts that transaction, so they cannot
//! retry: a lost race surfaces as the violating error and the client
//! retries the whole create. The unique constraints stay the backstop: a
//! duplicate VNI, zone or /24 is never written.

use sqlx::PgConnection;
use sqlx::types::ipnet::{IpNet, Ipv4Net};
use uuid::Uuid;

use super::{Error, RESERVED_SUBNETS, Result, check_range, lost_race, v4};

/// The first VRF VNI handed out (NET-01). VRF VNIs live in 1..=16_777_215;
/// starting at 1000 leaves room for future static assignments.
pub const VRF_VNI_BASE: i32 = 1_000;
/// The largest VNI: a 24-bit VXLAN network identifier (NET-06).
pub const VNI_MAX: i32 = 16_777_215;

/// One advisory lock key for every VNI allocation, whether the VNI is a
/// VPC's VRF VNI or a subnet's VNI. Serializing all VNI picks on this single
/// lock keeps VRF and subnet VNIs from ever colliding (NET-06).
const VNI_LOCK_KEY: i64 = 0x6e_65_70_68_76_6e_69;

/// Take one transaction-scoped advisory lock for all VNI allocations. Held
/// until the caller's transaction ends, so a concurrent allocator blocks
/// here, then sees the first allocator's committed row (NET-06).
async fn lock_vnis(conn: &mut PgConnection) -> Result<()> {
    sqlx::query("select pg_advisory_xact_lock($1)")
        .bind(VNI_LOCK_KEY)
        .execute(conn)
        .await?;
    Ok(())
}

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
    lock_vnis(&mut *conn).await?;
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
    lock_vnis(&mut *conn).await?;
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
#[cfg(test)]
mod tests_subnet;
