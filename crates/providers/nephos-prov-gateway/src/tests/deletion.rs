//! Gateway allocation races with recursive gateway and project deletion.

use nephos_engine::project::cascade_delete_project;
use nephos_ipam::{VmidPurpose, allocate_vmid};

use super::*;

#[tokio::test]
async fn delete_after_an_aborted_initial_create_intent_has_no_vmid_to_remove() {
    let Some(f) = Fixture::new([
        Call::Ensure("node-1", false),
        Call::Find(None),
        Call::Find(None),
    ])
    .await
    else {
        return;
    };
    let host = f.host_with_storage("node-1").await;
    f.subnet("10.10.40.0/24", "vneta", false).await;
    // Abort the transaction as the worker attempts its first durable intent.
    sqlx::raw_sql(
        "create function interrupt_gateway_intent() returns trigger language plpgsql as $$
         begin
             raise exception 'interrupted before persisting create intent';
         end $$;
         create trigger interrupt_gateway_intent before update on resources
         for each row when (new.status->'pending_create_vmids'
                             is distinct from old.status->'pending_create_vmids')
         execute function interrupt_gateway_intent()",
    )
    .execute(&f.pool)
    .await
    .unwrap();
    let mut r = f.resource().await;
    assert!(matches!(f.reconcile(&mut r).await, Outcome::Failed(_)));
    assert!(f.pve.created().is_empty());
    assert_eq!(f.status().await.pending_create_vmids, None);
    let mut deleting = f.resource().await;
    assert_eq!(
        GatewayProvider.delete(&f.ctx(), &mut deleting).await,
        Outcome::Done
    );
    assert_eq!(f.placement().await, Some((None, Some(host))));
    let vmids: i64 = sqlx::query_scalar("select count(*) from vmids")
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(vmids, 0);
}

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
    let Some((f, host, mut stale)) = super::follow::built([
        Call::Find(Some("node-1")),
        Call::State("stopped", None),
        Call::Destroy(true),
        Call::Task("vzdestroy", Some("OK")),
        Call::Occupancy(DEFAULT_VMID_MIN as u32, VmidOccupancy::Free),
        Call::Find(None),
    ])
    .await
    else {
        return;
    };

    // Recursive deletion marks its snapshot in memory, including when its
    // VPC ancestor has no persisted deletion marker of its own.
    let mut deleting = stale.clone();
    deleting.request_deletion(OffsetDateTime::now_utc());
    assert_eq!(
        GatewayProvider.delete(&f.ctx(), &mut deleting).await,
        Outcome::Done
    );
    assert_eq!(f.placement().await, Some((None, Some(host))));

    // The engine has yet to remove the gateway row, and this worker loaded
    // its snapshot before deletion. Any Proxmox call fails the empty script.
    assert_eq!(
        GatewayProvider.reconcile(&f.ctx(), &mut stale).await,
        Outcome::Wait(
            "gateway deletion is in progress".into(),
            Duration::from_secs(5)
        )
    );
    assert_eq!(f.placement().await, Some((None, Some(host))));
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
async fn project_cascade_preserves_a_vmid_reused_after_gateway_delete() {
    let Some((f, _, mut gateway)) = super::follow::built([
        Call::Find(Some("node-1")),
        Call::State("stopped", None),
        Call::Destroy(true),
        Call::Task("vzdestroy", Some("OK")),
        Call::Occupancy(DEFAULT_VMID_MIN as u32, VmidOccupancy::Free),
        Call::Find(None),
    ])
    .await
    else {
        return;
    };
    let project = gateway.project_id.as_uuid();

    // A gateway delete can commit its VMID release before the project gets
    // its marker, even if the engine has yet to remove the gateway row.
    assert_eq!(
        GatewayProvider.delete(&f.ctx(), &mut gateway).await,
        Outcome::Done
    );
    assert_eq!(f.placement().await.unwrap().0, None);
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
