//! Persistence and validation for ordered VPC firewall rules.

use std::ops::Bound;

use sqlx::postgres::types::PgRange;
use sqlx::types::ipnet::{IpNet, Ipv4Net};
use sqlx::{PgConnection, PgExecutor, PgPool};
use uuid::Uuid;

/// Traffic direction, matching PostgreSQL's `fw_direction`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, sqlx::Type)]
#[sqlx(type_name = "fw_direction", rename_all = "lowercase")]
pub enum Direction {
    In,
    Out,
}

/// Rule action, matching PostgreSQL's `fw_action`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, sqlx::Type)]
#[sqlx(type_name = "fw_action", rename_all = "lowercase")]
pub enum Action {
    Accept,
    Drop,
    Reject,
}

/// Rule protocol, matching PostgreSQL's `ip_protocol`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, sqlx::Type)]
#[sqlx(type_name = "ip_protocol", rename_all = "lowercase")]
pub enum Protocol {
    Any,
    Tcp,
    Udp,
    Icmp,
}

/// A firewall rule with an optional IPv4 peer and inclusive port bounds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rule {
    pub action: Action,
    pub protocol: Protocol,
    pub peer_cidr: Option<Ipv4Net>,
    pub port_range: Option<(u16, u16)>,
    pub comment: Option<String>,
}

/// Rules in evaluation order. An empty list uses the VPC policy.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VpcFirewall {
    pub inbound: Vec<Rule>,
    pub outbound: Vec<Rule>,
}

/// Why a rule could not be read or replaced.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Invalid(String),
    #[error("no VPC has this id")]
    NotFound,
    #[error("database: {0}")]
    Sql(#[from] sqlx::Error),
}

pub type Result<T> = std::result::Result<T, Error>;

#[derive(sqlx::FromRow)]
struct RuleRow {
    direction: Direction,
    action: Action,
    protocol: Protocol,
    peer_cidr: Option<IpNet>,
    port_range: Option<PgRange<i32>>,
    comment: Option<String>,
}

fn read_ports(range: PgRange<i32>) -> Result<(u16, u16)> {
    // PostgreSQL canonicalizes int4range to an included start and excluded end.
    if let (Bound::Included(start), Bound::Excluded(end)) = (range.start, range.end)
        && let (Ok(start), Some(end)) = (u16::try_from(start), end.checked_sub(1))
        && let Ok(end) = u16::try_from(end)
        && start > 0
        && start <= end
    {
        return Ok((start, end));
    }
    Err(Error::Invalid(
        "stored firewall port range is invalid".into(),
    ))
}

/// Read each direction's rules ordered by position.
pub async fn get<'e>(db: impl PgExecutor<'e>, vpc_id: Uuid) -> Result<VpcFirewall> {
    let rows = sqlx::query_as::<_, RuleRow>(
        "select direction, action, protocol, peer_cidr, port_range, comment
         from vpc_firewall_rules where vpc_id = $1 order by direction, position",
    )
    .bind(vpc_id)
    .fetch_all(db)
    .await?;

    let mut firewall = VpcFirewall::default();
    for row in rows {
        let peer_cidr = match row.peer_cidr {
            None => None,
            Some(IpNet::V4(net)) => Some(net),
            Some(IpNet::V6(_)) => {
                return Err(Error::Invalid("stored firewall peer must be IPv4".into()));
            }
        };
        let rule = Rule {
            action: row.action,
            protocol: row.protocol,
            peer_cidr,
            port_range: row.port_range.map(read_ports).transpose()?,
            comment: row.comment,
        };
        match row.direction {
            Direction::In => firewall.inbound.push(rule),
            Direction::Out => firewall.outbound.push(rule),
        }
    }
    Ok(firewall)
}

const MAX_RULES: usize = 100;

fn validate(rules: &[Rule]) -> Result<()> {
    if rules.len() > MAX_RULES {
        return Err(Error::Invalid("at most 100 rules per direction".into()));
    }
    for rule in rules {
        if let Some((start, end)) = rule.port_range {
            if !matches!(rule.protocol, Protocol::Tcp | Protocol::Udp) {
                return Err(Error::Invalid("port ranges require TCP or UDP".into()));
            }
            if start == 0 || start > end {
                return Err(Error::Invalid(
                    "port range must be ascending and use ports 1 to 65535".into(),
                ));
            }
        }
        if rule
            .comment
            .as_deref()
            .is_some_and(|comment| comment.chars().count() > 200 || comment.contains(['\r', '\n']))
        {
            return Err(Error::Invalid(
                "comment must be at most 200 characters with no newline".into(),
            ));
        }
    }
    Ok(())
}

/// Atomically replace one direction on `pool`, in a transaction of its own.
/// Empty rules restore that direction's policy. Kept for callers that change a
/// single direction; the API replaces both at once with [`replace_both`].
pub async fn replace(
    pool: &PgPool,
    vpc_id: Uuid,
    direction: Direction,
    rules: &[Rule],
) -> Result<()> {
    validate(rules)?;
    let mut tx = pool.begin().await?;
    lock_vpc(&mut tx, vpc_id).await?;
    if replace_direction(&mut tx, vpc_id, direction, rules).await? == RuleChange::Enforcement {
        bump_hosts(&mut tx).await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Atomically replace both directions inside the caller's transaction (#372).
///
/// Calling [`replace`] twice commits one direction before the other is even
/// validated, so a failure in between leaves the two directions half-updated.
/// This runs in one transaction the caller controls: a failure part-way leaves
/// nothing changed, and the VPC's generation bump and reconcile job can commit
/// together. The VPC row is locked once, serialising concurrent writers.
/// Returns true if either stored list changed, including comment edits.
pub async fn replace_both(
    conn: &mut PgConnection,
    vpc_id: Uuid,
    inbound: &[Rule],
    outbound: &[Rule],
) -> Result<bool> {
    validate(inbound)?;
    validate(outbound)?;
    lock_vpc(conn, vpc_id).await?;
    let inbound_change = replace_direction(conn, vpc_id, Direction::In, inbound).await?;
    let outbound_change = replace_direction(conn, vpc_id, Direction::Out, outbound).await?;
    if inbound_change == RuleChange::Enforcement || outbound_change == RuleChange::Enforcement {
        bump_hosts(conn).await?;
    }
    Ok(inbound_change != RuleChange::Unchanged || outbound_change != RuleChange::Unchanged)
}

/// Locks the VPC row (`for no key update`), serialising writers even when a
/// direction has no rows to lock yet. `NotFound` when the VPC is absent.
async fn lock_vpc(conn: &mut PgConnection, vpc_id: Uuid) -> Result<()> {
    sqlx::query_scalar::<_, Uuid>("select id from vpcs where id = $1 for no key update")
        .bind(vpc_id)
        .fetch_optional(&mut *conn)
        .await?
        .ok_or(Error::NotFound)?;
    Ok(())
}

/// Bump the revisions of hosts receiving the cluster-wide SDN policy.
async fn bump_hosts(conn: &mut PgConnection) -> Result<()> {
    sqlx::query("select bump_vpc_firewall_hosts()")
        .execute(conn)
        .await?;
    Ok(())
}

#[derive(PartialEq, Eq)]
enum RuleChange {
    Unchanged,
    Comments,
    Enforcement,
}

/// Replace one direction in order and report what changed. The caller has
/// validated `rules` and holds the VPC lock.
async fn replace_direction(
    conn: &mut PgConnection,
    vpc_id: Uuid,
    direction: Direction,
    rules: &[Rule],
) -> Result<RuleChange> {
    let existing = get(&mut *conn, vpc_id).await?;
    let existing = match direction {
        Direction::In => existing.inbound,
        Direction::Out => existing.outbound,
    };
    let rules: Vec<_> = rules
        .iter()
        .cloned()
        .map(|mut rule| {
            rule.peer_cidr = rule.peer_cidr.map(|net| net.trunc());
            rule
        })
        .collect();
    if rules == existing {
        return Ok(RuleChange::Unchanged);
    }
    let enforcement_changed = rules.len() != existing.len()
        || rules.iter().zip(&existing).any(|(a, b)| {
            (a.action, a.protocol, a.peer_cidr, a.port_range)
                != (b.action, b.protocol, b.peer_cidr, b.port_range)
        });

    sqlx::query("delete from vpc_firewall_rules where vpc_id = $1 and direction = $2")
        .bind(vpc_id)
        .bind(direction)
        .execute(&mut *conn)
        .await?;

    for (position, rule) in (0_i16..).zip(&rules) {
        let ports = rule.port_range.map(|(start, end)| PgRange {
            start: Bound::Included(i32::from(start)),
            end: Bound::Included(i32::from(end)),
        });
        sqlx::query(
            "insert into vpc_firewall_rules
             (vpc_id, direction, position, action, protocol, peer_cidr, port_range, comment)
             values ($1, $2, $3, $4, $5, $6, $7, $8)",
        )
        .bind(vpc_id)
        .bind(direction)
        .bind(position)
        .bind(rule.action)
        .bind(rule.protocol)
        .bind(rule.peer_cidr.map(IpNet::V4))
        .bind(ports)
        .bind(rule.comment.as_deref())
        .execute(&mut *conn)
        .await?;
    }
    Ok(if enforcement_changed {
        RuleChange::Enforcement
    } else {
        RuleChange::Comments
    })
}

#[cfg(test)]
#[path = "vpc_firewall_tests.rs"]
mod atomicity_tests;

#[cfg(test)]
mod tests;
