//! Coverage for VMID quarantine across orphan reaping.

use super::*;

#[tokio::test]
async fn orphan_vmid_reaper_keeps_an_aged_quarantined_gateway_vmid() {
    let Some((_test, pool)) = setup().await else {
        return;
    };
    let vmid: i32 = sqlx::query_scalar(
        "insert into vmids (vmid, purpose, allocated_at)
         values ($1, 'gateway', now() - interval '2 hours') returning vmid",
    )
    .bind(DEFAULT_VMID_MIN)
    .fetch_one(&pool)
    .await
    .expect("reserve a gateway VMID");
    sqlx::query("insert into quarantined_vmids (vmid, gateway_id, reason) values ($1, $2, $3)")
        .bind(vmid)
        .bind(Uuid::now_v7())
        .bind("create outcome unknown after INTENT_SETTLE")
        .execute(&pool)
        .await
        .expect("quarantine the reservation");

    assert_eq!(reap_orphan_vmid(&pool, 15).await.expect("reap"), 0);
    assert_eq!(
        allocate_vmid(&pool, VmidPurpose::Gateway, DEFAULT_VMID_MIN)
            .await
            .expect("next gateway VMID"),
        vmid + 1
    );
}
