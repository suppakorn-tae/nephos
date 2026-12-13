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
