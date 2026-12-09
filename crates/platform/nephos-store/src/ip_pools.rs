//! Persistence and validation for pseudo-public IP pools and their exclusions.

use std::net::{IpAddr, Ipv4Addr};

use sqlx::types::ipnet::{IpNet, Ipv4Net};
use sqlx::{PgConnection, PgExecutor, PgPool};
use uuid::Uuid;

/// A configured pool, with current usage and allocatable capacity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pool {
    pub id: Uuid,
    pub name: String,
    pub subnet: Ipv4Net,
    pub range_start: Ipv4Addr,
    pub range_end: Ipv4Addr,
    pub gateway: Ipv4Addr,
    pub vlan_id: Option<u16>,
    pub enabled: bool,
    pub exclusions: Vec<Ipv4Addr>,
    pub used: i64,
    pub size: i64,
}

/// A pool definition supplied by the caller.
#[derive(Clone, Debug)]
pub struct NewPool {
    pub name: String,
    pub subnet: Ipv4Net,
    pub range_start: Ipv4Addr,
    pub range_end: Ipv4Addr,
    pub gateway: Ipv4Addr,
    pub vlan_id: Option<u16>,
    pub exclusions: Vec<Ipv4Addr>,
}

/// Why a pool operation failed.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    Conflict(String),
    #[error("no IP pool has this id")]
    NotFound,
    #[error("database: {0}")]
    Sql(#[from] sqlx::Error),
}

pub type Result<T> = std::result::Result<T, Error>;

#[derive(sqlx::FromRow)]
struct PoolRow {
    id: Uuid,
    name: String,
    subnet: IpNet,
    range_start: IpAddr,
    range_end: IpAddr,
    gateway: IpAddr,
    vlan_id: Option<i16>,
    enabled: bool,
    exclusions: Vec<IpAddr>,
    used: i64,
}

impl TryFrom<PoolRow> for Pool {
    type Error = Error;

    fn try_from(row: PoolRow) -> Result<Self> {
        let IpNet::V4(subnet) = row.subnet else {
            return Err(Error::Invalid("IP pool subnet must be IPv4".into()));
        };
        let range_start = ipv4(row.range_start)?;
        let range_end = ipv4(row.range_end)?;
        let exclusions = row
            .exclusions
            .into_iter()
            .map(ipv4)
            .collect::<Result<Vec<_>>>()?;
        let range = range_start..=range_end;
        let excluded = exclusions
            .iter()
            .filter(|address| range.contains(*address))
            .count() as i64;
        Ok(Self {
            id: row.id,
            name: row.name,
            subnet,
            range_start,
            range_end,
            gateway: ipv4(row.gateway)?,
            vlan_id: row.vlan_id.map(|vlan| vlan as u16),
            enabled: row.enabled,
            exclusions,
            used: row.used,
            size: i64::from(u32::from(range_end)) - i64::from(u32::from(range_start)) + 1
                - excluded,
        })
    }
}

fn ipv4(address: IpAddr) -> Result<Ipv4Addr> {
    match address {
        IpAddr::V4(address) => Ok(address),
        IpAddr::V6(_) => Err(Error::Invalid("IP pool addresses must be IPv4".into())),
    }
}

async fn read_rows(db: impl PgExecutor<'_>, id: Option<Uuid>) -> Result<Vec<Pool>> {
    sqlx::query_as::<_, PoolRow>(
        "select p.id, p.name, p.subnet, p.range_start, p.range_end, p.gateway, p.vlan_id, p.enabled,
                array(select x.address from ip_pool_exclusions x
                       where x.pool_id = p.id order by x.address) as exclusions,
                (select count(*) from pseudo_public_ips i where i.pool_id = p.id) as used
           from ip_pools p where ($1::uuid is null or p.id = $1) order by p.name",
    )
    .bind(id)
    .fetch_all(db)
    .await?
    .into_iter()
    .map(Pool::try_from)
    .collect()
}

fn validate(p: &NewPool) -> Result<()> {
    if !(16..=30).contains(&p.subnet.prefix_len()) {
        return Err(Error::Invalid(
            "IP pool prefix must be /16 through /30".into(),
        ));
    }
    if p.range_start > p.range_end {
        return Err(Error::Invalid(
            "IP pool range start must not exceed its end".into(),
        ));
    }
    let addresses = [p.range_start, p.range_end, p.gateway]
        .into_iter()
        .chain(p.exclusions.iter().copied());
    if addresses
        .into_iter()
        .any(|address| !p.subnet.contains(&address))
    {
        return Err(Error::Invalid(
            "IP pool range, gateway and exclusions must be in the subnet".into(),
        ));
    }
    if (p.range_start..=p.range_end).contains(&p.gateway) {
        return Err(Error::Invalid(
            "IP pool gateway must be outside the range".into(),
        ));
    }
    if p.vlan_id.is_some_and(|vlan| !(1..=4094).contains(&vlan)) {
        return Err(Error::Invalid(
            "IP pool VLAN must be between 1 and 4094".into(),
        ));
    }
    Ok(())
}

async fn validate_available(db: &mut PgConnection, p: &NewPool, id: Option<Uuid>) -> Result<()> {
    let range: Option<String> =
        sqlx::query_scalar("select value #>> '{}' from settings where key = 'network.vpc_range'")
            .fetch_optional(&mut *db)
            .await?
            .flatten();
    let vpc_range: Ipv4Net = range
        .as_deref()
        .unwrap_or("172.16.0.0/16")
        .parse()
        .map_err(|_| Error::Invalid("network.vpc_range must be an IPv4 CIDR".into()))?;
    if p.subnet.contains(&vpc_range.network()) || vpc_range.contains(&p.subnet.network()) {
        return Err(Error::Invalid(
            "IP pool subnet overlaps the VPC range".into(),
        ));
    }

    let subnet = IpNet::V4(p.subnet.trunc());
    let (taken, overlaps): (bool, bool) = sqlx::query_as(
        "select coalesce(bool_or(name = $1 or subnet = $2::cidr), false),
                coalesce(bool_or(subnet && $2::cidr), false)
           from ip_pools where ($3::uuid is null or id <> $3)",
    )
    .bind(&p.name)
    .bind(subnet)
    .bind(id)
    .fetch_one(db)
    .await?;
    if taken {
        return Err(Error::Conflict(
            "IP pool name or subnet is already taken".into(),
        ));
    }
    if overlaps {
        return Err(Error::Invalid(
            "IP pool subnet overlaps another pool".into(),
        ));
    }
    Ok(())
}

fn exclusion_addresses(p: &NewPool) -> Vec<IpAddr> {
    p.exclusions.iter().copied().map(IpAddr::V4).collect()
}

async fn insert_exclusions(db: &mut PgConnection, id: Uuid, exclusions: &[IpAddr]) -> Result<()> {
    sqlx::query(
        "insert into ip_pool_exclusions (pool_id, address)
         select $1, address from unnest($2::inet[]) as address on conflict do nothing",
    )
    .bind(id)
    .bind(exclusions)
    .execute(db)
    .await?;
    Ok(())
}

async fn read_pool(db: impl PgExecutor<'_>, id: Uuid) -> Result<Option<Pool>> {
    Ok(read_rows(db, Some(id)).await?.pop())
}

/// Creates an enabled pool and its exclusions in one transaction.
pub async fn create_pool(pool: &PgPool, p: &NewPool) -> Result<Pool> {
    validate(p)?;
    let mut tx = pool.begin().await?;
    // Serialize overlap checks and writes even for different pool IDs.
    sqlx::query("lock table ip_pools in share row exclusive mode")
        .execute(&mut *tx)
        .await?;
    validate_available(&mut tx, p, None).await?;
    let id: Uuid = sqlx::query_scalar(
        "insert into ip_pools (name, subnet, range_start, range_end, gateway, vlan_id)
         values ($1, $2, $3, $4, $5, $6) returning id",
    )
    .bind(&p.name)
    .bind(IpNet::V4(p.subnet.trunc()))
    .bind(IpAddr::V4(p.range_start))
    .bind(IpAddr::V4(p.range_end))
    .bind(IpAddr::V4(p.gateway))
    .bind(p.vlan_id.map(|vlan| vlan as i16))
    .fetch_one(&mut *tx)
    .await?;
    insert_exclusions(&mut tx, id, &exclusion_addresses(p)).await?;
    let saved = read_pool(&mut *tx, id).await?.ok_or(Error::NotFound)?;
    tx.commit().await?;
    Ok(saved)
}

/// Lists pools with exclusions and held-address counts from the same snapshot.
pub async fn list_pools(pool: &PgPool) -> Result<Vec<Pool>> {
    read_rows(pool, None).await
}

/// Fetches one pool with its exclusions and held-address count.
pub async fn get_pool(pool: &PgPool, id: Uuid) -> Result<Option<Pool>> {
    read_pool(pool, id).await
}

async fn lock_for_edit(db: &mut PgConnection) -> Result<()> {
    // IPAM reads pool bounds and inserts into pseudo_public_ips in one statement.
    // Wait for earlier allocations and keep new inserts out until the edit commits.
    sqlx::query("lock table ip_pools, pseudo_public_ips in share row exclusive mode")
        .execute(db)
        .await?;
    Ok(())
}

/// Updates an existing pool and replaces its exclusions without invalidating any held IP.
pub async fn update_pool(pool: &PgPool, id: Uuid, p: &NewPool, enabled: bool) -> Result<Pool> {
    validate(p)?;
    let mut tx = pool.begin().await?;
    lock_for_edit(&mut tx).await?;
    let subnet: IpNet = sqlx::query_scalar("select subnet from ip_pools where id = $1")
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(Error::NotFound)?;
    if subnet != IpNet::V4(p.subnet.trunc()) {
        return Err(Error::Invalid("IP pool subnet cannot change".into()));
    }
    validate_available(&mut tx, p, Some(id)).await?;
    let exclusions = exclusion_addresses(p);
    let start = IpAddr::V4(p.range_start);
    let end = IpAddr::V4(p.range_end);
    let conflict: Option<IpAddr> = sqlx::query_scalar(
        "select address from pseudo_public_ips
          where pool_id = $1 and (address not between $2 and $3 or address = any($4))
          order by address limit 1",
    )
    .bind(id)
    .bind(start)
    .bind(end)
    .bind(&exclusions)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(address) = conflict {
        return Err(Error::Conflict(format!("address {address} is in use")));
    }
    sqlx::query(
        "update ip_pools set name = $2, range_start = $3, range_end = $4, gateway = $5,
                             vlan_id = $6, enabled = $7 where id = $1",
    )
    .bind(id)
    .bind(&p.name)
    .bind(start)
    .bind(end)
    .bind(IpAddr::V4(p.gateway))
    .bind(p.vlan_id.map(|vlan| vlan as i16))
    .bind(enabled)
    .execute(&mut *tx)
    .await?;
    sqlx::query("delete from ip_pool_exclusions where pool_id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    insert_exclusions(&mut tx, id, &exclusions).await?;
    let saved = read_pool(&mut *tx, id).await?.ok_or(Error::NotFound)?;
    tx.commit().await?;
    Ok(saved)
}

/// Deletes an unused pool and its exclusions. A missing pool returns false.
pub async fn delete_pool(pool: &PgPool, id: Uuid) -> Result<bool> {
    let mut tx = pool.begin().await?;
    lock_for_edit(&mut tx).await?;
    let used: bool =
        sqlx::query_scalar("select exists(select from pseudo_public_ips where pool_id = $1)")
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
    if used {
        return Err(Error::Conflict("pool has addresses in use".into()));
    }
    let deleted = sqlx::query("delete from ip_pools where id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    tx.commit().await?;
    Ok(deleted != 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gateway_inside_range_is_invalid() {
        let start = Ipv4Addr::new(10, 10, 40, 100);
        let p = NewPool {
            name: "pool".into(),
            subnet: "10.10.40.0/24".parse().unwrap(),
            range_start: start,
            range_end: Ipv4Addr::new(10, 10, 40, 110),
            gateway: start,
            vlan_id: None,
            exclusions: Vec::new(),
        };
        assert!(matches!(validate(&p), Err(Error::Invalid(_))));
    }
}
