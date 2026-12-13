//! Compare owned Proxmox SDN zones with VPC allocations and provider defaults.

use std::collections::{HashMap, HashSet};

use pve_client::{Zone, ZoneSpec};
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

use super::{DriftKind, Error, ProxmoxSource, Result, record_finding};

#[derive(sqlx::FromRow)]
struct DbZone {
    id: Uuid,
    project_id: Uuid,
    sdn_zone: String,
    vrf_vni: i32,
    ready: bool,
}

pub(super) async fn detect(
    pool: &PgPool,
    source: &dyn ProxmoxSource,
    zone_spec: fn(String, u32) -> ZoneSpec,
) -> Result<u64> {
    let actual = source.list_zones().await?;
    let desired: Vec<DbZone> = sqlx::query_as(
        "select r.id, r.project_id, v.sdn_zone, v.vrf_vni,
                (r.deleting_at is null and r.status @> '{\"ready\": true}') as ready
         from vpcs v join resources r on r.id = v.id",
    )
    .fetch_all(pool)
    .await
    .map_err(Error::Database)?;
    let actual_by_id: HashMap<_, _> = actual.iter().map(|z| (z.id.as_str(), z)).collect();
    let allocated_ids: HashSet<_> = desired.iter().map(|z| z.sdn_zone.as_str()).collect();

    let mut findings = 0;
    for db_zone in desired.iter().filter(|z| z.ready) {
        let (kind, fields) = match actual_by_id.get(db_zone.sdn_zone.as_str()) {
            None => (DriftKind::Missing, vec![]),
            Some(zone) => {
                let spec = zone_spec(db_zone.sdn_zone.clone(), db_zone.vrf_vni as u32);
                let fields = differing_fields(&spec, zone);
                if fields.is_empty() {
                    continue;
                }
                (DriftKind::Changed, fields)
            }
        };
        record_finding(
            pool,
            "sdn_zone",
            Some(db_zone.project_id),
            Some(db_zone.id),
            json!({
                "drift_kind": kind.as_str(),
                "zone_id": db_zone.sdn_zone,
                "differing_fields": fields,
            }),
        )
        .await?;
        findings += 1;
    }

    for zone in actual
        .iter()
        .filter(|z| !allocated_ids.contains(z.id.as_str()))
    {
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

fn same_members(left: &[String], right: &[String]) -> bool {
    left.iter().collect::<HashSet<_>>() == right.iter().collect::<HashSet<_>>()
}

fn differing_fields(desired: &ZoneSpec, actual: &Zone) -> Vec<&'static str> {
    [
        ("type", actual.kind != "evpn"),
        ("vrf-vxlan", actual.vrf_vxlan != Some(desired.vrf_vxlan)),
        (
            "controller",
            actual.controller.as_ref() != Some(&desired.controller),
        ),
        (
            "exitnodes",
            !same_members(&actual.exit_nodes, &desired.exit_nodes),
        ),
        (
            "exitnodes-primary",
            actual.exit_node_primary != desired.exit_node_primary,
        ),
        ("nodes", !same_members(&actual.nodes, &desired.nodes)),
    ]
    .into_iter()
    .filter_map(|(field, differs)| differs.then_some(field))
    .collect()
}
