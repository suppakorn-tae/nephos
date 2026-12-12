//! Validates and persists ordered security group rules for the generic resource routes.

use async_trait::async_trait;
use ipnet::{IpNet, Ipv4Net};
use nephos_store::vpc_firewall::{Action, Direction, Protocol};
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use super::spec::{KindSpecStore, SpecError, invalid, object};

const MAX_RULES_PER_DIRECTION: usize = 100;

/// Stores the desired security group and its rules, independently of Proxmox.
pub struct SecgroupSpecStore;

struct Rule {
    direction: Direction,
    action: Action,
    protocol: Protocol,
    peer_cidr: Option<IpNet>,
    peer_group_id: Option<Uuid>,
    ports: Option<(u16, u16)>,
    comment: Option<String>,
}

fn field_error(index: usize, field: &str, hint: &str) -> SpecError {
    invalid(format!("invalid rules[{index}].{field}"), hint)
}

fn optional<T: DeserializeOwned>(
    rule: &Map<String, Value>,
    index: usize,
    key: &str,
    hint: &str,
) -> Result<Option<T>, SpecError> {
    serde_json::from_value(rule.get(key).cloned().unwrap_or(Value::Null))
        .map_err(|_| field_error(index, key, hint))
}

impl Rule {
    fn parse(index: usize, value: &Value) -> Result<Self, SpecError> {
        let input = value
            .as_object()
            .ok_or_else(|| invalid(format!("invalid rules[{index}]"), "send a rule object"))?;
        const FIELDS: &[&str] = &[
            "direction",
            "action",
            "protocol",
            "peer_cidr",
            "peer_group_id",
            "ports",
            "comment",
        ];
        if let Some(field) = input.keys().find(|key| !FIELDS.contains(&key.as_str())) {
            return Err(field_error(index, field, "use a supported rule field"));
        }
        let direction = match input.get("direction").and_then(Value::as_str) {
            Some("in") => Direction::In,
            Some("out") => Direction::Out,
            _ => return Err(field_error(index, "direction", "use in or out")),
        };
        let action = match input.get("action").map_or(Some("accept"), Value::as_str) {
            Some("accept") => Action::Accept,
            Some("drop") => Action::Drop,
            Some("reject") => Action::Reject,
            _ => return Err(field_error(index, "action", "use accept, drop or reject")),
        };
        let protocol = match input.get("protocol").and_then(Value::as_str) {
            Some("any") => Protocol::Any,
            Some("tcp") => Protocol::Tcp,
            Some("udp") => Protocol::Udp,
            Some("icmp") => Protocol::Icmp,
            _ => return Err(field_error(index, "protocol", "use any, tcp, udp or icmp")),
        };
        let peer_cidr = optional::<Ipv4Net>(input, index, "peer_cidr", "use an IPv4 CIDR")?
            .map(|net| IpNet::V4(net.trunc()));
        let peer_group_id = optional(input, index, "peer_group_id", "use a security group UUID")?;
        if peer_cidr.is_some() && peer_group_id.is_some() {
            return Err(field_error(
                index,
                "peer_group_id",
                "choose either peer_cidr or peer_group_id",
            ));
        }
        let ports_hint = "use a port or inclusive range from 1 to 65535";
        let ports = optional::<String>(input, index, "ports", ports_hint)?
            .map(|value| {
                if !matches!(protocol, Protocol::Tcp | Protocol::Udp) {
                    return Err(field_error(index, "ports", "ports require tcp or udp"));
                }
                parse_ports(&value).ok_or_else(|| field_error(index, "ports", ports_hint))
            })
            .transpose()?;
        let comment_hint = "use 1 to 150 printable ASCII characters without surrounding spaces";
        let comment: Option<String> = optional(input, index, "comment", comment_hint)?;
        if comment.as_deref().is_some_and(|text| {
            text.is_empty()
                || text.len() > 150
                || text != text.trim()
                || !text.bytes().all(|byte| (b' '..=b'~').contains(&byte))
        }) {
            return Err(field_error(index, "comment", comment_hint));
        }
        Ok(Self {
            direction,
            action,
            protocol,
            peer_cidr,
            peer_group_id,
            ports,
            comment,
        })
    }
}

fn parse_ports(value: &str) -> Option<(u16, u16)> {
    let (start, end) = value.split_once('-').unwrap_or((value, value));
    let start = start.parse::<u16>().ok()?;
    let end = end.parse::<u16>().ok()?;
    (start > 0 && start <= end).then_some((start, end))
}

fn parse_rules(spec: &Value, require_rules: bool) -> Result<Vec<Rule>, SpecError> {
    let spec = object(spec)?;
    if let Some(key) = spec.keys().find(|key| key.as_str() != "rules") {
        return Err(invalid(
            format!("unknown spec field {key}"),
            "send the rules array",
        ));
    }
    let Some(rules) = spec.get("rules") else {
        return if require_rules {
            Err(invalid("missing rules", "send the replacement rules array"))
        } else {
            Ok(Vec::new())
        };
    };
    let rules = rules
        .as_array()
        .ok_or_else(|| invalid("invalid rules", "send an array of rules"))?;
    let too_many = || invalid("too many rules", "send at most 100 rules per direction");
    if rules.len() > 2 * MAX_RULES_PER_DIRECTION {
        return Err(too_many());
    }
    let rules = rules
        .iter()
        .enumerate()
        .map(|(index, value)| Rule::parse(index, value))
        .collect::<Result<Vec<_>, _>>()?;
    let inbound = rules
        .iter()
        .filter(|rule| rule.direction == Direction::In)
        .count();
    if inbound > MAX_RULES_PER_DIRECTION || rules.len() - inbound > MAX_RULES_PER_DIRECTION {
        return Err(too_many());
    }
    Ok(rules)
}

async fn check_peers(
    conn: &mut PgConnection,
    resource_id: Uuid,
    rules: &[Rule],
) -> Result<(), SpecError> {
    let peers: Vec<_> = rules.iter().filter_map(|rule| rule.peer_group_id).collect();
    if peers.is_empty() {
        return Ok(());
    }
    // Keep a peer live through commit. NOWAIT avoids deadlock when concurrent
    // edits already hold the write locks on their own resource rows.
    let available: Vec<Uuid> = sqlx::query_scalar(
        "select peer.id from resources owner
         join resources peer on peer.project_id = owner.project_id
         join security_groups g on g.id = peer.id
         where owner.id = $1 and peer.id <> owner.id
           and peer.id = any($2) and peer.deleting_at is null
         order by peer.id for share of peer nowait",
    )
    .bind(resource_id)
    .bind(&peers)
    .fetch_all(conn)
    .await
    .map_err(|error| {
        if error
            .as_database_error()
            .and_then(|err| err.code())
            .as_deref()
            == Some("55P03")
        {
            SpecError::Conflict("a peer security group is busy; retry the change")
        } else {
            error.into()
        }
    })?;
    for (index, rule) in rules.iter().enumerate() {
        if rule
            .peer_group_id
            .is_some_and(|id| !available.contains(&id))
        {
            return Err(field_error(
                index,
                "peer_group_id",
                "choose another available security group in this project",
            ));
        }
    }
    Ok(())
}

async fn insert_rules(
    conn: &mut PgConnection,
    resource_id: Uuid,
    rules: &[Rule],
) -> Result<(), SpecError> {
    for (position, rule) in (0_i16..).zip(rules) {
        let (start, end) = rule.ports.unzip();
        sqlx::query(
            "insert into security_group_rules
                 (security_group_id, position, direction, action, protocol, peer_cidr,
                  peer_group_id, port_range, comment)
             values ($1, $2, $3, $4, $5, $6, $7,
                     case when $8::int is not null then int4range($8, $9, '[]') end, $10)",
        )
        .bind(resource_id)
        .bind(position)
        .bind(rule.direction)
        .bind(rule.action)
        .bind(rule.protocol)
        .bind(rule.peer_cidr)
        .bind(rule.peer_group_id)
        .bind(start.map(i32::from))
        .bind(end.map(i32::from))
        .bind(&rule.comment)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

#[async_trait]
impl KindSpecStore for SecgroupSpecStore {
    fn kind(&self) -> &str {
        "secgroup"
    }

    async fn validate(
        &self,
        _pool: &PgPool,
        _project_id: Uuid,
        new: &Value,
        old: Option<&Value>,
    ) -> Result<(), SpecError> {
        parse_rules(new, old.is_some())?;
        Ok(())
    }

    async fn insert(
        &self,
        conn: &mut PgConnection,
        resource_id: Uuid,
        spec: &Value,
    ) -> Result<(), SpecError> {
        let rules = parse_rules(spec, false)?;
        check_peers(conn, resource_id, &rules).await?;
        // Keep the Proxmox identity independent of the editable resource name.
        let pve_group = format!("ng{:016x}", resource_id.as_u128() as u64);
        sqlx::query("insert into security_groups (id, pve_group) values ($1, $2)")
            .bind(resource_id)
            .bind(pve_group)
            .execute(&mut *conn)
            .await?;
        insert_rules(conn, resource_id, &rules).await
    }

    async fn update(
        &self,
        conn: &mut PgConnection,
        resource_id: Uuid,
        spec: &Value,
    ) -> Result<(), SpecError> {
        let rules = parse_rules(spec, true)?;
        check_peers(conn, resource_id, &rules).await?;
        sqlx::query("delete from security_group_rules where security_group_id = $1")
            .bind(resource_id)
            .execute(&mut *conn)
            .await?;
        insert_rules(conn, resource_id, &rules).await
    }

    async fn read(&self, pool: &PgPool, resource_id: Uuid) -> Result<Option<Value>, SpecError> {
        let rules: Option<Value> = sqlx::query_scalar(
            "select coalesce(
                 (select jsonb_agg(jsonb_build_object(
                      'direction', direction, 'protocol', protocol, 'action', action,
                      'peer_cidr', peer_cidr::text, 'peer_group_id', peer_group_id,
                      'ports', case
                          when upper(port_range) = lower(port_range) + 1
                              then lower(port_range)::text
                          when port_range is not null
                              then lower(port_range) || '-' || (upper(port_range) - 1)
                      end, 'comment', comment
                  ) order by position, direction)
                  from security_group_rules where security_group_id = g.id),
                 '[]'::jsonb)
             from security_groups g where g.id = $1",
        )
        .bind(resource_id)
        .fetch_optional(pool)
        .await?;
        Ok(rules.map(|rules| json!({ "rules": rules })))
    }
}
