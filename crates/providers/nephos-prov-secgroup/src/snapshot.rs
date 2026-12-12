//! Reads typed security group rules and authoritative private IPv4 membership.

use ipnet::IpNet;
use nephos_store::vpc_firewall::{Action, Direction, Protocol};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::peers::GroupAddresses;

#[derive(sqlx::FromRow)]
pub(super) struct RuleRow {
    pub position: i16,
    pub direction: Direction,
    pub action: Action,
    pub protocol: Protocol,
    pub peer_cidr: Option<IpNet>,
    pub peer_group_id: Option<Uuid>,
    pub has_ports: bool,
    pub first_port: Option<i32>,
    pub last_port: Option<i32>,
    pub comment: Option<String>,
}

pub(super) async fn group(
    conn: &mut PgConnection,
    id: Uuid,
    deleting: bool,
) -> sqlx::Result<Option<(String, Uuid)>> {
    sqlx::query_as(
        "select g.pve_group, r.project_id from security_groups g
         join resources r using (id)
         where g.id = $1 and ($2 or r.deleting_at is null)",
    )
    .bind(id)
    .bind(deleting)
    .fetch_optional(conn)
    .await
}

pub(super) async fn project_groups(
    conn: &mut PgConnection,
    project: Uuid,
    except: Uuid,
) -> sqlx::Result<Vec<String>> {
    sqlx::query_scalar(
        "select g.pve_group from security_groups g join resources r using (id)
         where r.project_id = $1 and g.id <> $2 order by g.id",
    )
    .bind(project)
    .bind(except)
    .fetch_all(conn)
    .await
}

pub(super) async fn rules(conn: &mut PgConnection, id: Uuid) -> sqlx::Result<Vec<RuleRow>> {
    sqlx::query_as(
        "select position, direction, action, protocol, peer_cidr, peer_group_id,
                port_range is not null as has_ports, lower(port_range) as first_port, upper(port_range) - 1 as last_port, comment
         from security_group_rules where security_group_id = $1
         order by position, direction",
    )
    .bind(id)
    .fetch_all(conn)
    .await
}

pub(super) async fn addresses(
    conn: &mut PgConnection,
    project: Option<Uuid>,
) -> sqlx::Result<GroupAddresses> {
    let rows: Vec<(Uuid, Option<std::net::IpAddr>)> = sqlx::query_as(
        "select g.id, vm.private_ip
         from security_groups g join resources peer on peer.id = g.id
         left join vm_security_groups m on m.security_group_id = g.id
         left join (virtual_machines vm join resources member on member.id = vm.id)
           on vm.id = m.vm_id and member.project_id = peer.project_id
           and member.deleting_at is null and family(vm.private_ip) = 4
         where peer.deleting_at is null and ($1::uuid is null or peer.project_id = $1)
           and ($1::uuid is not null or exists (
               select 1 from security_group_rules rule
               join resources owner on owner.id = rule.security_group_id
               where rule.peer_group_id = g.id and owner.project_id = peer.project_id
                 and owner.deleting_at is null
           ))",
    )
    .bind(project)
    .fetch_all(conn)
    .await?;
    let mut snapshot = GroupAddresses::new();
    for (id, addr) in rows {
        let addresses = snapshot.entry(id).or_default();
        if let Some(std::net::IpAddr::V4(addr)) = addr {
            addresses.insert(addr);
        }
    }
    Ok(snapshot)
}
