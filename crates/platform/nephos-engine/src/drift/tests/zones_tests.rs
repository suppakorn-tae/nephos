//! Regression coverage for SDN zone drift during the VPC lifecycle.

use serde_json::json;

use super::{
    FakeProxmox, insert_zone_resource, test_db, zone_findings, zone_json, zone_project, zone_spec,
    zones,
};

#[tokio::test]
async fn failed_creation_suppresses_drift_for_unready_zone() {
    let Some((_test, pool)) = test_db().await else {
        return;
    };
    let project = zone_project(&pool).await;
    let resource = insert_zone_resource(&pool, project, "nxcreate", 1001, false).await;
    sqlx::query(
        "insert into operations (project_id, resource_id, resource_kind, resource_name, action, status, finished_at)
         values ($1, $2, 'vpc', 'nxcreate', 'create', 'failed', now())",
    )
    .bind(project)
    .bind(resource)
    .execute(&pool)
    .await
    .unwrap();

    let mut actual = zone_json("nxcreate", 1001);
    actual["exitnodes-primary"] = json!("node-2");
    let fake = FakeProxmox {
        zones: vec![serde_json::from_value(actual).unwrap()],
        ..FakeProxmox::new()
    };
    assert_eq!(zones::detect(&pool, &fake, zone_spec).await.unwrap(), 0);
    assert!(zone_findings(&pool).await.is_empty());
}

/// Registers a host that is (or is not) marked as an exit node.
async fn insert_host(pool: &sqlx::PgPool, pve_node: &str, exit_priority: Option<i16>) {
    sqlx::query(
        "insert into hosts (name, pve_node, cpu_threads, memory_mib, exit_priority)
         values ($1, $1, 8, 65536, $2)",
    )
    .bind(pve_node)
    .bind(exit_priority)
    .execute(pool)
    .await
    .unwrap();
}

/// A spec the way the VPC provider reports it: no fixed exit nodes.
fn inventory_spec(id: String, vrf_vxlan: u32) -> pve_client::ZoneSpec {
    pve_client::ZoneSpec {
        exit_nodes: vec![],
        exit_node_primary: None,
        ..zone_spec(id, vrf_vxlan)
    }
}

async fn inventory_findings(pool: &sqlx::PgPool, zones_json: serde_json::Value) -> u64 {
    let fake = FakeProxmox {
        zones: serde_json::from_value(zones_json).unwrap(),
        ..FakeProxmox::new()
    };
    zones::detect(pool, &fake, inventory_spec).await.unwrap()
}

#[tokio::test]
async fn exit_nodes_are_checked_against_the_exit_hosts_when_the_spec_has_none() {
    let Some((_test, pool)) = test_db().await else {
        return;
    };
    let project = zone_project(&pool).await;
    insert_zone_resource(&pool, project, "nxok", 1001, true).await;
    insert_host(&pool, "pve-a", Some(100)).await;
    insert_host(&pool, "pve-b", Some(150)).await;
    insert_host(&pool, "pve-c", None).await;

    let mut ok = zone_json("nxok", 1001);
    ok["exitnodes"] = json!("pve-b,pve-a");
    ok["exitnodes-primary"] = json!("pve-b");
    assert_eq!(inventory_findings(&pool, json!([ok])).await, 0);

    // The names the old code hardcoded are no hosts here: drift.
    assert_eq!(
        inventory_findings(&pool, json!([zone_json("nxok", 1001)])).await,
        1
    );
    let fields = &zone_findings(&pool).await[0]["differing_fields"];
    assert_eq!(fields, &json!(["exitnodes"]));
}

#[tokio::test]
async fn an_unmarked_host_and_a_missing_primary_are_drift() {
    let Some((_test, pool)) = test_db().await else {
        return;
    };
    let project = zone_project(&pool).await;
    insert_zone_resource(&pool, project, "nxbad", 1001, true).await;
    insert_host(&pool, "pve-a", Some(100)).await;
    insert_host(&pool, "pve-c", None).await;

    let mut unmarked = zone_json("nxbad", 1001);
    unmarked["exitnodes"] = json!("pve-a,pve-c");
    unmarked["exitnodes-primary"] = json!("pve-a");
    assert_eq!(inventory_findings(&pool, json!([unmarked])).await, 1);

    let mut no_primary = zone_json("nxbad", 1001);
    no_primary["exitnodes"] = json!("pve-a");
    no_primary
        .as_object_mut()
        .unwrap()
        .remove("exitnodes-primary");
    assert_eq!(inventory_findings(&pool, json!([no_primary])).await, 1);
    let fields: Vec<_> = zone_findings(&pool)
        .await
        .into_iter()
        .map(|f| f["differing_fields"].clone())
        .collect();
    assert!(fields.contains(&json!(["exitnodes"])), "{fields:?}");
    assert!(fields.contains(&json!(["exitnodes-primary"])), "{fields:?}");
}

#[tokio::test]
async fn with_no_marked_host_every_host_is_an_allowed_exit_node() {
    let Some((_test, pool)) = test_db().await else {
        return;
    };
    let project = zone_project(&pool).await;
    insert_zone_resource(&pool, project, "nxlab", 1001, true).await;
    insert_host(&pool, "pve-contract", None).await;

    let mut lab = zone_json("nxlab", 1001);
    lab["exitnodes"] = json!("pve-contract");
    lab["exitnodes-primary"] = json!("pve-contract");
    assert_eq!(inventory_findings(&pool, json!([lab])).await, 0);
}
