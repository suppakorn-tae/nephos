//! Persistence and validation for ordered VPC firewall rules.

use std::ops::Bound;

use sqlx::PgConnection;
use sqlx::PgPool;
use sqlx::postgres::types::PgRange;
use sqlx::types::ipnet::{IpNet, Ipv4Net};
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
pub async fn get(pool: &PgPool, vpc_id: Uuid) -> Result<VpcFirewall> {
    let rows = sqlx::query_as::<_, RuleRow>(
        "select direction, action, protocol, peer_cidr, port_range, comment
         from vpc_firewall_rules where vpc_id = $1 order by direction, position",
    )
    .bind(vpc_id)
    .fetch_all(pool)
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
    replace_direction(&mut tx, vpc_id, direction, rules).await?;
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
pub async fn replace_both(
    conn: &mut PgConnection,
    vpc_id: Uuid,
    inbound: &[Rule],
    outbound: &[Rule],
) -> Result<()> {
    validate(inbound)?;
    validate(outbound)?;
    lock_vpc(conn, vpc_id).await?;
    replace_direction(conn, vpc_id, Direction::In, inbound).await?;
    replace_direction(conn, vpc_id, Direction::Out, outbound).await?;
    Ok(())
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

/// Deletes one direction's rules and re-inserts `rules` in order. The caller
/// has validated `rules` and holds the VPC lock.
async fn replace_direction(
    conn: &mut PgConnection,
    vpc_id: Uuid,
    direction: Direction,
    rules: &[Rule],
) -> Result<()> {
    sqlx::query("delete from vpc_firewall_rules where vpc_id = $1 and direction = $2")
        .bind(vpc_id)
        .bind(direction)
        .execute(&mut *conn)
        .await?;

    for (position, rule) in (0_i16..).zip(rules) {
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
        .bind(rule.peer_cidr.map(|net| IpNet::V4(net.trunc())))
        .bind(ports)
        .bind(rule.comment.as_deref())
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

#[cfg(test)]
#[path = "vpc_firewall_tests.rs"]
mod atomicity_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::fresh_database;

    pub(super) async fn vpc(pool: &PgPool) -> Uuid {
        sqlx::query_scalar(
            "with project as (insert into projects (name) values ('test') returning id),
             resource as (
                 insert into resources (project_id, kind, name)
                 select id, 'vpc', 'test-vpc' from project returning id
             )
             insert into vpcs (id, vrf_vni, sdn_zone)
             select id, 6000, 'testvpc' from resource returning id",
        )
        .fetch_one(pool)
        .await
        .unwrap()
    }

    pub(super) fn rule(action: Action) -> Rule {
        Rule {
            action,
            protocol: Protocol::Udp,
            peer_cidr: Some("10.10.40.0/24".parse().unwrap()),
            port_range: Some((1, 65535)),
            comment: Some("example rule".into()),
        }
    }

    #[tokio::test]
    async fn replace_then_get_keeps_order() {
        let Some((_test, db)) = fresh_database().await else {
            return;
        };
        let pool = db.pool();
        let id = vpc(pool).await;
        let rules = vec![
            rule(Action::Reject),
            rule(Action::Accept),
            rule(Action::Drop),
        ];
        replace(pool, id, Direction::In, &rules).await.unwrap();
        assert_eq!(get(pool, id).await.unwrap().inbound, rules);

        replace(pool, id, Direction::In, &rules[1..]).await.unwrap();
        assert_eq!(get(pool, id).await.unwrap().inbound, rules[1..]);
    }

    #[tokio::test]
    async fn replace_other_direction_untouched() {
        let Some((_test, db)) = fresh_database().await else {
            return;
        };
        let pool = db.pool();
        let id = vpc(pool).await;
        let outbound = [rule(Action::Accept)];
        replace(pool, id, Direction::Out, &outbound).await.unwrap();
        replace(pool, id, Direction::In, &[rule(Action::Drop)])
            .await
            .unwrap();
        replace(pool, id, Direction::In, &[]).await.unwrap();
        let stored = get(pool, id).await.unwrap();
        assert!(stored.inbound.is_empty());
        assert_eq!(stored.outbound, outbound);
    }

    #[test]
    fn port_range_needs_tcp_or_udp() {
        let mut example = rule(Action::Accept);
        for protocol in [Protocol::Any, Protocol::Icmp] {
            example.protocol = protocol;
            assert!(matches!(
                validate(&[example.clone()]),
                Err(Error::Invalid(_))
            ));
        }
        example.protocol = Protocol::Tcp;
        for ports in [(0, 65), (25, 24)] {
            example.port_range = Some(ports);
            assert!(matches!(
                validate(&[example.clone()]),
                Err(Error::Invalid(_))
            ));
        }
    }

    #[test]
    fn limit_100() {
        let mut rules = vec![rule(Action::Accept); 100];
        validate(&rules).unwrap();
        rules.push(rule(Action::Drop));
        assert!(matches!(
            validate(&rules),
            Err(Error::Invalid(message)) if message == "at most 100 rules per direction"
        ));
    }

    #[test]
    fn comments_count_characters_and_refuse_newlines() {
        let mut example = rule(Action::Accept);
        example.comment = Some("å".repeat(200));
        validate(std::slice::from_ref(&example)).unwrap();
        for invalid in [
            "å".repeat(201),
            "first\nsecond".into(),
            "first\rsecond".into(),
        ] {
            example.comment = Some(invalid);
            let result = validate(std::slice::from_ref(&example));
            assert!(matches!(result, Err(Error::Invalid(_))));
        }
    }

    #[tokio::test]
    async fn empty_vpc_has_empty_lists() {
        let Some((_test, db)) = fresh_database().await else {
            return;
        };
        let pool = db.pool();
        assert_eq!(
            get(pool, vpc(pool).await).await.unwrap(),
            VpcFirewall::default()
        );
    }

    #[tokio::test]
    async fn concurrent_replacements_keep_each_direction_whole() {
        let Some((_test, db)) = fresh_database().await else {
            return;
        };
        let pool = db.pool();
        let id = vpc(pool).await;
        let first = vec![rule(Action::Drop); 24];
        let second = vec![rule(Action::Reject); 12];
        let outbound = [rule(Action::Accept)];
        let (a, b, opposite) = tokio::join!(
            replace(pool, id, Direction::In, &first),
            replace(pool, id, Direction::In, &second),
            replace(pool, id, Direction::Out, &outbound),
        );
        a.unwrap();
        b.unwrap();
        opposite.unwrap();
        let result = get(pool, id).await.unwrap();
        assert!(result.inbound == first || result.inbound == second);
        assert_eq!(result.outbound, outbound);
    }
}
