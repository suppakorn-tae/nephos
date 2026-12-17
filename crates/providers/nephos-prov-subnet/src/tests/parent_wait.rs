//! A subnet waits for its parent VPC instead of failing; a bad parent fails it clearly.

use super::*;

/// A project with a `vpc` resource row but no `vpcs` row yet (still provisioning).
async fn project_with_unprovisioned_vpc(pool: &sqlx::PgPool) -> (uuid::Uuid, ResourceId) {
    let project = uuid::Uuid::now_v7();
    sqlx::query("insert into projects (id, name) values ($1, 'proj')")
        .bind(project)
        .execute(pool)
        .await
        .expect("project");
    let vpc_id = ResourceId::new();
    insert_resource(pool, project, vpc_id, "vpc", "vpc-1").await;
    (project, vpc_id)
}

async fn insert_vpcs_row(pool: &sqlx::PgPool, vpc_id: ResourceId) {
    sqlx::query(
        "insert into vpcs (id, kind, vrf_vni, sdn_zone) values ($1, 'vpc', 1000, 'nxaabbcc')",
    )
    .bind(vpc_id.as_uuid())
    .execute(pool)
    .await
    .expect("vpcs row");
}

async fn subnet_rows(pool: &sqlx::PgPool) -> i64 {
    sqlx::query_scalar("select count(*) from subnets")
        .fetch_one(pool)
        .await
        .expect("count")
}

fn assert_waits_for_vpc(outcome: &Outcome) {
    match outcome {
        Outcome::Wait(reason, after) => {
            assert_eq!(reason.as_str(), "waiting for the VPC");
            assert_eq!(*after, RETRY_AFTER);
        }
        other => panic!("expected Wait, got {other:?}"),
    }
}

#[tokio::test]
async fn waits_until_the_vpc_row_exists_then_allocates() {
    let Some((_test, pool)) = setup().await else {
        return;
    };
    let (project, vpc_id) = project_with_unprovisioned_vpc(&pool).await;
    let sdn = FakeSdn::new();
    let ctx = ctx_for(&pool, &sdn);
    let provider = SubnetProvider;
    let mut r = new_subnet(&pool, project, "sub-1", spec_for(vpc_id, None)).await;

    // The VPC has no `vpcs` row yet: wait, repeatedly, without failing.
    for _ in 0..3 {
        let outcome = provider.reconcile(&ctx, &mut r).await;
        assert_waits_for_vpc(&outcome);
        assert_ne!(r.phase, Phase::Error);
        assert_eq!(subnet_rows(&pool).await, 0, "nothing was allocated");
        assert!(r.status.cidr.is_none());
    }

    // The VPC provider writes its row: the same subnet now allocates and settles.
    insert_vpcs_row(&pool, vpc_id).await;
    run(&provider, &ctx, &mut r).await;
    assert_eq!(r.phase, Phase::Ready);
    assert_eq!(subnet_rows(&pool).await, 1);
    assert!(r.status.cidr.is_some());
}

#[tokio::test]
async fn fails_when_the_vpc_resource_is_failed() {
    let Some((_test, pool)) = setup().await else {
        return;
    };
    let (project, vpc_id) = project_with_unprovisioned_vpc(&pool).await;
    sqlx::query(
        "update resources set phase = 'error', error_reason = 'no free zone' where id = $1",
    )
    .bind(vpc_id.as_uuid())
    .execute(&pool)
    .await
    .expect("fail the vpc");
    let ctx = ctx_for(&pool, &FakeSdn::new());
    let mut r = new_subnet(&pool, project, "sub-1", spec_for(vpc_id, None)).await;

    match SubnetProvider.reconcile(&ctx, &mut r).await {
        Outcome::Failed(e) => {
            assert!(e.to_string().contains("vpc-1"), "names the VPC: {e}");
            assert!(e.to_string().contains("failed"), "says it failed: {e}");
            assert!(
                e.to_string().contains("no free zone"),
                "gives the cause: {e}"
            );
        }
        other => panic!("expected Failed, got {other:?}"),
    }
    assert_eq!(subnet_rows(&pool).await, 0);
}

#[tokio::test]
async fn fails_when_the_vpc_is_gone_or_being_deleted() {
    let Some((_test, pool)) = setup().await else {
        return;
    };
    let (project, vpc_id) = project_with_unprovisioned_vpc(&pool).await;
    let ctx = ctx_for(&pool, &FakeSdn::new());

    // No `resources` row for the VPC at all.
    let missing = ResourceId::new();
    let mut r = new_subnet(&pool, project, "sub-1", spec_for(missing, None)).await;
    match SubnetProvider.reconcile(&ctx, &mut r).await {
        Outcome::Failed(e) => assert!(e.to_string().contains(&missing.to_string()), "{e}"),
        other => panic!("expected Failed, got {other:?}"),
    }

    // The VPC is being deleted.
    sqlx::query("update resources set deleting_at = now() where id = $1")
        .bind(vpc_id.as_uuid())
        .execute(&pool)
        .await
        .expect("mark deleting");
    let mut r = new_subnet(&pool, project, "sub-2", spec_for(vpc_id, None)).await;
    match SubnetProvider.reconcile(&ctx, &mut r).await {
        Outcome::Failed(e) => assert!(e.to_string().contains("vpc-1"), "{e}"),
        other => panic!("expected Failed, got {other:?}"),
    }
    assert_eq!(subnet_rows(&pool).await, 0);
}

#[tokio::test]
async fn a_vpc_deleted_before_the_insert_waits_instead_of_failing() {
    let Some((_test, pool)) = setup().await else {
        return;
    };
    // The parent check passed earlier; now `subnets.vpc_id` has no row to point at.
    let (project, vpc_id) = project_with_unprovisioned_vpc(&pool).await;
    let ctx = ctx_for(&pool, &FakeSdn::new());
    let r = new_subnet(&pool, project, "sub-1", spec_for(vpc_id, None)).await;

    let outcome = SubnetProvider
        .allocate_new(&ctx, &r)
        .await
        .expect_err("the foreign key rejects the insert");
    assert_waits_for_vpc(&outcome);
    assert_eq!(subnet_rows(&pool).await, 0);
}

#[tokio::test]
async fn a_missing_zone_after_allocation_waits() {
    let Some((_test, pool)) = setup().await else {
        return;
    };
    let (project, vpc_id) = insert_project_and_vpc(&pool).await;
    let sdn = FakeSdn::new();
    let ctx = ctx_for(&pool, &sdn);
    let provider = SubnetProvider;
    let mut r = new_subnet(&pool, project, "sub-1", spec_for(vpc_id, None)).await;
    // Allocate (step 1), then lose the VPC's `vpcs` row before step 2.
    assert!(matches!(
        provider.reconcile(&ctx, &mut r).await,
        Outcome::Progress(_)
    ));
    sqlx::query("delete from subnets where id = $1")
        .bind(r.id.as_uuid())
        .execute(&pool)
        .await
        .expect("free the subnet row so the vpcs row can go");
    sqlx::query("delete from vpcs where id = $1")
        .bind(vpc_id.as_uuid())
        .execute(&pool)
        .await
        .expect("drop the vpcs row");

    let outcome = provider.reconcile(&ctx, &mut r).await;
    assert_waits_for_vpc(&outcome);
    assert!(!r.status.vnet_created, "no VNet was staged");
    assert!(sdn.vnets().is_empty());
}
