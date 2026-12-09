//! Reconciliation races with recursive gateway deletion.

use super::*;

#[tokio::test]
async fn stale_reconcile_cannot_allocate_once_project_delete_starts() {
    let Some(f) = Fixture::new([]).await else {
        return;
    };
    let mut stale = f.resource().await;
    let mut deletion = f.pool.begin().await.unwrap();
    sqlx::query("update projects set deleting_at = now() where id = $1")
        .bind(stale.project_id.as_uuid())
        .execute(&mut *deletion)
        .await
        .unwrap();

    // The worker's snapshot predates the marker. A database lock must
    // serialize its allocation against the in-flight project update.
    let ctx = f.ctx();
    let mut reconcile = Box::pin(GatewayProvider.reconcile(&ctx, &mut stale));
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut reconcile)
            .await
            .is_err()
    );
    deletion.commit().await.unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), reconcile)
            .await
            .unwrap(),
        Outcome::Wait(
            "gateway deletion is in progress".into(),
            Duration::from_secs(5)
        )
    );
    assert_eq!(f.placement().await, Some((None, None)));
    let vmids: i64 = sqlx::query_scalar("select count(*) from vmids")
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(vmids, 0);
}

#[tokio::test]
async fn stale_reconcile_cannot_reallocate_after_recursive_delete() {
    let Some(f) = Fixture::new([]).await else {
        return;
    };
    assert!(matches!(f.run().await, ReconcileOutcome::Waiting { .. }));
    let mut stale = f.resource().await;
    assert_eq!(stale.status.ct_vmid, Some(DEFAULT_VMID_MIN as u32));
    f.host("node-1").await;

    // Recursive deletion marks its snapshot in memory, including when its
    // VPC ancestor has no persisted deletion marker of its own.
    let mut deleting = stale.clone();
    deleting.request_deletion(OffsetDateTime::now_utc());
    assert_eq!(
        GatewayProvider.delete(&f.ctx(), &mut deleting).await,
        Outcome::Done
    );
    assert_eq!(f.placement().await, Some((None, None)));

    // The engine has yet to remove the gateway row, and this worker loaded
    // its snapshot before deletion. Any Proxmox call fails the empty script.
    assert_eq!(
        GatewayProvider.reconcile(&f.ctx(), &mut stale).await,
        Outcome::Wait(
            "gateway deletion is in progress".into(),
            Duration::from_secs(5)
        )
    );
    assert_eq!(f.placement().await, Some((None, None)));
    let vmids: i64 = sqlx::query_scalar("select count(*) from vmids")
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(vmids, 0);
    let deletion: (bool, bool, String) = sqlx::query_as(
        "select g.deleting_at is not null, v.deleting_at is null, g.phase::text
         from resources g join resources v on v.id = g.parent_id where g.id = $1",
    )
    .bind(f.id)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(deletion, (true, true, "deleting".into()));
}
