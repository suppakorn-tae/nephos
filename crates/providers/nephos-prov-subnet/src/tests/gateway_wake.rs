//! Tests for gateway wake-ups from subnet lifecycle completion.

use super::*;
use uuid::Uuid;

async fn insert_gateway(pool: &PgPool, project: Uuid, vpc_id: ResourceId) -> Uuid {
    let gateway_id = ResourceId::new();
    insert_resource(pool, project, gateway_id, "gateway", "gateway-1").await;
    sqlx::query("insert into vpc_gateways (id, vpc_id) values ($1, $2)")
        .bind(gateway_id.as_uuid())
        .bind(vpc_id.as_uuid())
        .execute(pool)
        .await
        .expect("gateway");
    gateway_id.as_uuid()
}

async fn jobs(pool: &PgPool) -> Vec<(String, String, Option<Uuid>)> {
    sqlx::query_as("select job_type, dedupe_key, resource_id from jobs")
        .fetch_all(pool)
        .await
        .expect("gateway jobs")
}

async fn assert_gateway_job(pool: &PgPool, gateway_id: Uuid) {
    assert_eq!(
        jobs(pool).await,
        [(
            "reconcile".to_owned(),
            format!("reconcile:gateway:{gateway_id}"),
            Some(gateway_id),
        )],
    );
}

#[tokio::test]
async fn subnet_ready_enqueues_its_gateway() {
    let Some((_test, pool)) = setup().await else {
        return;
    };
    let (project, vpc_id) = insert_project_and_vpc(&pool).await;
    let gateway_id = insert_gateway(&pool, project, vpc_id).await;
    let ctx = ctx_for(&pool, &FakeSdn::new());
    let mut subnet = new_subnet(&pool, project, "sub-1", spec_for(vpc_id, None)).await;

    for _ in 0..3 {
        assert!(matches!(
            SubnetProvider.reconcile(&ctx, &mut subnet).await,
            Outcome::Progress(_)
        ));
    }
    assert!(matches!(
        SubnetProvider.reconcile(&ctx, &mut subnet).await,
        Outcome::Wait(..)
    ));
    assert!(jobs(&pool).await.is_empty());

    apply_ticket(&pool).await;
    for _ in 0..2 {
        assert_eq!(
            SubnetProvider.reconcile(&ctx, &mut subnet).await,
            Outcome::Done
        );
    }
    assert_gateway_job(&pool, gateway_id).await;
}

#[tokio::test]
async fn subnet_delete_enqueues_its_gateway() {
    let Some((_test, pool)) = setup().await else {
        return;
    };
    let (project, vpc_id) = insert_project_and_vpc(&pool).await;
    let ctx = ctx_for(&pool, &FakeSdn::new());
    let mut subnet = new_subnet(&pool, project, "sub-1", spec_for(vpc_id, None)).await;
    run(&SubnetProvider, &ctx, &mut subnet).await;
    let gateway_id = insert_gateway(&pool, project, vpc_id).await;

    for _ in 0..2 {
        assert!(matches!(
            SubnetProvider.delete(&ctx, &mut subnet).await,
            Outcome::Progress(_)
        ));
    }
    assert!(matches!(
        SubnetProvider.delete(&ctx, &mut subnet).await,
        Outcome::Wait(..)
    ));
    assert!(jobs(&pool).await.is_empty());

    apply_ticket(&pool).await;
    for _ in 0..2 {
        assert_eq!(
            SubnetProvider.delete(&ctx, &mut subnet).await,
            Outcome::Done
        );
    }
    assert_gateway_job(&pool, gateway_id).await;
}

#[tokio::test]
async fn no_gateway_is_fine() {
    let Some((_test, pool)) = setup().await else {
        return;
    };
    let (project, vpc_id) = insert_project_and_vpc(&pool).await;
    let ctx = ctx_for(&pool, &FakeSdn::new());
    let mut unallocated = new_subnet(&pool, project, "sub-new", spec_for(vpc_id, None)).await;
    assert_eq!(
        SubnetProvider.delete(&ctx, &mut unallocated).await,
        Outcome::Done
    );
    let mut subnet = new_subnet(&pool, project, "sub-1", spec_for(vpc_id, None)).await;
    run(&SubnetProvider, &ctx, &mut subnet).await;
    assert!(jobs(&pool).await.is_empty());
}

#[tokio::test]
async fn gateway_enqueue_failure_does_not_fail_subnet_readiness() {
    let Some((_test, pool)) = setup().await else {
        return;
    };
    let (project, vpc_id) = insert_project_and_vpc(&pool).await;
    insert_gateway(&pool, project, vpc_id).await;
    sqlx::query("alter table jobs add constraint reject_jobs check (false)")
        .execute(&pool)
        .await
        .expect("reject inserts in this test database");
    let ctx = ctx_for(&pool, &FakeSdn::new());
    let mut subnet = new_subnet(&pool, project, "sub-1", spec_for(vpc_id, None)).await;

    run(&SubnetProvider, &ctx, &mut subnet).await;

    assert_eq!(subnet.phase, Phase::Ready);
    assert!(jobs(&pool).await.is_empty());
}

async fn queue_gateway_job(pool: &PgPool, gateway_id: Uuid, leased: bool) {
    sqlx::query(
        "insert into jobs (job_type, dedupe_key, resource_id, run_after) \
         values ('reconcile', $1, $2, now() + interval '5 minutes')",
    )
    .bind(format!("reconcile:gateway:{gateway_id}"))
    .bind(gateway_id)
    .execute(pool)
    .await
    .expect("gateway job");
    if leased {
        sqlx::query(
            "update jobs set lease_owner = 'w', lease_expires_at = now() + interval '1 minute'",
        )
        .execute(pool)
        .await
        .expect("lease");
    }
}

async fn run_after_is_due(pool: &PgPool) -> bool {
    sqlx::query_scalar("select run_after <= now() from jobs")
        .fetch_one(pool)
        .await
        .expect("run_after")
}

#[tokio::test]
async fn wakes_a_gateway_that_is_watching() {
    let Some((_test, pool)) = setup().await else {
        return;
    };
    let (project, vpc_id) = insert_project_and_vpc(&pool).await;
    let gateway_id = insert_gateway(&pool, project, vpc_id).await;
    queue_gateway_job(&pool, gateway_id, false).await;
    let ctx = ctx_for(&pool, &FakeSdn::new());
    let mut subnet = new_subnet(&pool, project, "sub-1", spec_for(vpc_id, None)).await;

    run(&SubnetProvider, &ctx, &mut subnet).await;

    assert!(run_after_is_due(&pool).await);
    assert_gateway_job(&pool, gateway_id).await;
}

#[tokio::test]
async fn leaves_a_running_gateway_job_alone() {
    let Some((_test, pool)) = setup().await else {
        return;
    };
    let (project, vpc_id) = insert_project_and_vpc(&pool).await;
    let gateway_id = insert_gateway(&pool, project, vpc_id).await;
    queue_gateway_job(&pool, gateway_id, true).await;
    let ctx = ctx_for(&pool, &FakeSdn::new());
    let mut subnet = new_subnet(&pool, project, "sub-1", spec_for(vpc_id, None)).await;

    run(&SubnetProvider, &ctx, &mut subnet).await;

    assert!(!run_after_is_due(&pool).await);
    assert_gateway_job(&pool, gateway_id).await;
}
