//! Regression test for releasing stale gateway VMIDs on project cascade.

use nephos_ipam::{VmidPurpose, allocate_vmid_in};

use super::{cascade_delete_project, tests::insert_gateway};
use crate::project::tests::{insert_project, test_db};

#[tokio::test]
async fn cascade_releases_a_gateways_stale_vmid() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let project_id = insert_project(pool, "test-project-stale-gateway").await;
    let (gateway_id, current_vmid) = insert_gateway(pool, project_id).await;

    let mut tx = pool.begin().await.expect("begin stale gateway fixture");
    let stale_vmid = allocate_vmid_in(&mut tx, VmidPurpose::Gateway, current_vmid)
        .await
        .expect("reserve stale gateway VMID");
    assert_ne!(stale_vmid, current_vmid);
    sqlx::query("update vpc_gateways set stale_ct_vmid = $1, stale_node = 'node-1' where id = $2")
        .bind(stale_vmid)
        .bind(gateway_id)
        .execute(&mut *tx)
        .await
        .expect("set stale gateway container");
    tx.commit().await.expect("commit stale gateway fixture");

    cascade_delete_project(pool, project_id)
        .await
        .expect("cascade project");

    let remaining: Vec<i32> = sqlx::query_scalar("select vmid from vmids where vmid in ($1, $2)")
        .bind(current_vmid)
        .bind(stale_vmid)
        .fetch_all(pool)
        .await
        .expect("check gateway VMIDs");
    assert!(remaining.is_empty(), "gateway VMIDs remain: {remaining:?}");
}
