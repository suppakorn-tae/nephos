//! Gateway allocation races with recursive gateway and project deletion.

use nephos_engine::project::cascade_delete_project;
use nephos_ipam::{VmidPurpose, allocate_vmid};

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

#[tokio::test]
async fn gateway_delete_waits_for_project_to_release_its_vmid() {
    let Some(f) = Fixture::new([]).await else {
        return;
    };
    assert!(matches!(f.run().await, ReconcileOutcome::Waiting { .. }));
    let project = f.resource().await.project_id.as_uuid();
    sqlx::query("update resources set deleting_at = now() where id = $1")
        .bind(f.id)
        .execute(&f.pool)
        .await
        .unwrap();
    let mut deletion = f.pool.begin().await.unwrap();
    sqlx::query("update projects set deleting_at = now() where id = $1")
        .bind(project)
        .execute(&mut *deletion)
        .await
        .unwrap();

    let mut worker = Box::pin(f.run());
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut worker)
            .await
            .is_err()
    );
    deletion.commit().await.unwrap();
    let outcome = tokio::time::timeout(Duration::from_secs(5), worker)
        .await
        .unwrap();
    assert!(matches!(outcome, ReconcileOutcome::Waiting { .. }));

    // Even on retry, keep the subtype and its reference until the cascade
    // has captured it. Image test boot allocates without a referencing row.
    assert!(matches!(f.run().await, ReconcileOutcome::Waiting { .. }));
    assert_eq!(f.placement().await, Some((Some(DEFAULT_VMID_MIN), None)));
    let other = allocate_vmid(&f.pool, VmidPurpose::Vm, DEFAULT_VMID_MIN)
        .await
        .unwrap();
    assert_eq!(other, DEFAULT_VMID_MIN + 1);
    cascade_delete_project(&f.pool, project).await.unwrap();
    assert_eq!(f.placement().await, None);
    let reused = allocate_vmid(&f.pool, VmidPurpose::Vm, DEFAULT_VMID_MIN)
        .await
        .unwrap();
    assert_eq!(reused, DEFAULT_VMID_MIN);
    cascade_delete_project(&f.pool, project).await.unwrap();
    assert_vm_reservations(&f.pool, &[reused, other]).await;
}

#[tokio::test]
async fn project_cascade_preserves_a_vmid_reused_after_gateway_delete() {
    let Some(f) = Fixture::new([]).await else {
        return;
    };
    assert!(matches!(f.run().await, ReconcileOutcome::Waiting { .. }));
    let mut gateway = f.resource().await;
    let project = gateway.project_id.as_uuid();

    // A gateway delete can commit its VMID release before the project gets
    // its marker, even if the engine has yet to remove the gateway row.
    assert_eq!(
        GatewayProvider.delete(&f.ctx(), &mut gateway).await,
        Outcome::Done
    );
    assert_eq!(f.placement().await, Some((None, None)));
    let reused = allocate_vmid(&f.pool, VmidPurpose::Vm, DEFAULT_VMID_MIN)
        .await
        .unwrap();
    assert_eq!(reused, DEFAULT_VMID_MIN);
    sqlx::query("update projects set deleting_at = now() where id = $1")
        .bind(project)
        .execute(&f.pool)
        .await
        .unwrap();
    cascade_delete_project(&f.pool, project).await.unwrap();
    assert_eq!(f.placement().await, None);
    assert_vm_reservations(&f.pool, &[reused]).await;
}

async fn assert_vm_reservations(pool: &PgPool, expected: &[i32]) {
    let actual: Vec<i32> =
        sqlx::query_scalar("select vmid from vmids where purpose = 'vm' order by vmid")
            .fetch_all(pool)
            .await
            .unwrap();
    assert_eq!(actual, expected);
}
