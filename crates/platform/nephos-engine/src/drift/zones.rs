//! Compare owned Proxmox SDN zones with VPC allocations and provider defaults.

use std::collections::{HashMap, HashSet};

use pve_client::{Zone, ZoneSpec};
use serde_json::json;
use sqlx::PgPool;
use time::OffsetDateTime;
use uuid::Uuid;

use super::{DriftKind, Error, ProxmoxSource, Result, record_finding};

#[derive(PartialEq, Eq, sqlx::FromRow)]
struct DbZone {
    id: Uuid,
    project_id: Uuid,
    sdn_zone: String,
    vrf_vni: i32,
    ready: bool,
    lifecycle_operation_id: Option<Uuid>,
    lifecycle_active: bool,
    delete_failed: bool,
    updated_at: OffsetDateTime,
}

/// `zone_spec` gives the zone Nephos expects for an ID and VRF VNI. A spec
/// without exit nodes leaves them to the host inventory: the zone's exit
/// nodes must then be registered exit hosts (see [`exit_hosts`]).
pub(super) async fn detect(
    pool: &PgPool,
    source: &dyn ProxmoxSource,
    zone_spec: impl Fn(String, u32) -> ZoneSpec,
) -> Result<u64> {
    let exit_hosts = exit_hosts(pool).await?;
    let before = db_zones(pool).await?;
    let actual = source.list_running_zones().await?;
    let actual_by_id: HashMap<_, _> = actual.iter().map(|z| (z.id.as_str(), z)).collect();

    // Listings silently omit zones outside the token's effective ACLs. Confirm
    // absence with a listing taken after those privileges have been checked.
    let mut missing = HashSet::new();
    for (id, zone) in &before {
        if zone.ready
            && !zone.lifecycle_active
            && !actual_by_id.contains_key(id.as_str())
            && source.can_list_zone(id).await?
        {
            missing.insert(id.as_str());
        }
    }
    if !missing.is_empty() {
        for zone in source.list_running_zones().await? {
            missing.remove(zone.id.as_str());
        }
    }

    // A lifecycle operation can start or finish while the Proxmox reads are in flight.
    let after = db_zones(pool).await?;

    let mut findings = 0;
    for (id, db_zone) in &before {
        if db_zone.lifecycle_active || after.get(id) != Some(db_zone) {
            continue;
        }
        let (kind, fields) = match actual_by_id.get(id.as_str()) {
            None if missing.contains(id.as_str()) => (DriftKind::Missing, vec![]),
            Some(zone)
                if (db_zone.ready || db_zone.delete_failed) && zone.has_required_fields() =>
            {
                let spec = zone_spec(id.clone(), db_zone.vrf_vni as u32);
                let fields = differing_fields(&spec, zone, &exit_hosts);
                if fields.is_empty() {
                    continue;
                }
                (DriftKind::Changed, fields)
            }
            _ => continue,
        };
        record_finding(
            pool,
            "sdn_zone",
            Some(db_zone.project_id),
            Some(db_zone.id),
            json!({
                "drift_kind": kind.as_str(),
                "zone_id": id,
                "differing_fields": fields,
            }),
        )
        .await?;
        findings += 1;
    }

    for zone in actual {
        if !zone.has_required_fields()
            || before.contains_key(&zone.id)
            || after.contains_key(&zone.id)
        {
            continue;
        }
        record_finding(
            pool,
            "sdn_zone",
            None,
            None,
            json!({
                "drift_kind": DriftKind::Extra.as_str(),
                "zone_id": zone.id,
                "differing_fields": [],
            }),
        )
        .await?;
        findings += 1;
    }
    Ok(findings)
}

/// The Proxmox node names of the hosts that may be exit nodes: the hosts with
/// `exit_priority` set, or every host when none is marked (the same choice
/// the VPC provider makes when it creates a zone).
async fn exit_hosts(pool: &PgPool) -> Result<HashSet<String>> {
    let nodes: Vec<String> = sqlx::query_scalar(
        "select pve_node from hosts
         where exit_priority is not null
            or not exists (select 1 from hosts where exit_priority is not null)",
    )
    .fetch_all(pool)
    .await
    .map_err(Error::Database)?;
    Ok(nodes.into_iter().collect())
}

async fn db_zones(pool: &PgPool) -> Result<HashMap<String, DbZone>> {
    // An explicit delete supersedes provisioning, as in the reconciler. Keep
    // terminal operations in the snapshot so a failed delete ends suppression
    // even if a superseded provisioning operation still appears open.
    let rows: Vec<DbZone> = sqlx::query_as(
        "select r.id, r.project_id, v.sdn_zone, v.vrf_vni, r.updated_at,
                r.status @> '{\"ready\": true}' as ready,
                lifecycle.id as lifecycle_operation_id,
                coalesce(lifecycle.status in ('queued', 'running', 'waiting'), false) as lifecycle_active,
                coalesce(lifecycle.action = 'delete' and lifecycle.status = 'failed', false) as delete_failed
         from vpcs v join resources r on r.id = v.id
         left join lateral (
             select o.id, o.action, o.status from operations o
             where o.resource_id = r.id and o.action in ('create', 'update', 'reconcile', 'delete')
             order by (o.action = 'delete') desc, o.created_at desc, o.id desc limit 1
         ) lifecycle on true",
    )
    .fetch_all(pool)
    .await
    .map_err(Error::Database)?;
    Ok(rows
        .into_iter()
        .map(|row| (row.sdn_zone.clone(), row))
        .collect())
}

fn same_members(left: &[String], right: &[String]) -> bool {
    left.iter().collect::<HashSet<_>>() == right.iter().collect::<HashSet<_>>()
}

fn differing_fields(
    desired: &ZoneSpec,
    actual: &Zone,
    exit_hosts: &HashSet<String>,
) -> Vec<&'static str> {
    // A spec without exit nodes leaves them to the host inventory: the zone
    // needs exit nodes that are all exit hosts, and a primary among them.
    let from_inventory = desired.exit_nodes.is_empty();
    let (exit_nodes_differ, primary_differs) = if from_inventory {
        (
            actual.exit_nodes.is_empty()
                || actual.exit_nodes.iter().any(|n| !exit_hosts.contains(n)),
            actual
                .exit_node_primary
                .as_ref()
                .is_none_or(|p| !actual.exit_nodes.contains(p)),
        )
    } else {
        (
            !same_members(&actual.exit_nodes, &desired.exit_nodes),
            actual.exit_node_primary != desired.exit_node_primary,
        )
    };
    let mut fields: Vec<_> = [
        ("type", actual.kind != "evpn"),
        ("vrf-vxlan", actual.vrf_vxlan != Some(desired.vrf_vxlan)),
        (
            "controller",
            actual.controller.as_ref() != Some(&desired.controller),
        ),
        ("exitnodes", exit_nodes_differ),
        ("exitnodes-primary", primary_differs),
        ("nodes", !same_members(&actual.nodes, &desired.nodes)),
    ]
    .into_iter()
    .filter_map(|(field, differs)| differs.then_some(field))
    .collect();
    if actual.kind == "evpn" {
        let settings = &actual.settings;
        // The provider leaves MTU to underlay-based derivation and the other
        // optional features at their defaults. Proxmox generates the anycast
        // MAC and Nephos has no stored value to compare it against.
        fields.extend(
            [
                ("ipam", settings.ipam.is_some()),
                ("mtu", settings.mtu.is_some()),
                ("rt-import", settings.rt_import.is_some()),
                ("rt-export", settings.rt_export.is_some()),
                ("dns", settings.dns.is_some()),
                ("reversedns", settings.reversedns.is_some()),
                ("dnszone", settings.dnszone.is_some()),
                (
                    "secondary-controllers",
                    !settings.secondary_controllers.is_empty(),
                ),
                ("vxlan-port", settings.vxlan_port.unwrap_or(4789) != 4789),
                ("advertise-subnets", settings.advertise_subnets),
                (
                    "disable-arp-nd-suppression",
                    settings.disable_arp_nd_suppression,
                ),
                ("exitnodes-local-routing", settings.exitnodes_local_routing),
                (
                    "bridge-disable-mac-learning",
                    settings.bridge_disable_mac_learning,
                ),
            ]
            .into_iter()
            .filter_map(|(field, differs)| differs.then_some(field)),
        );
    }
    fields
}
