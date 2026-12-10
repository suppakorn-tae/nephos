//! Tests for gateway wake-ups from subnet lifecycle completion.

use super::*;
use nephos_engine::operations::{
    EngineResource, Provider as EngineProvider, Registry, Step as EngineStep,
};
use nephos_engine::queue::{NewJob, Queue, WorkerId};
use nephos_engine::reconcile::{ReconcileOutcome, Reconciler};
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

fn gateway_job(gateway_id: Uuid) -> NewJob {
    NewJob::new("reconcile", format!("reconcile:gateway:{gateway_id}")).for_resource(gateway_id)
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
    let job =
        gateway_job(gateway_id).run_after(OffsetDateTime::now_utc() + time::Duration::minutes(5));
    Queue::new(&pool).enqueue(&job).await.expect("gateway job");
    let ctx = ctx_for(&pool, &FakeSdn::new());
    let mut subnet = new_subnet(&pool, project, "sub-1", spec_for(vpc_id, None)).await;

    run(&SubnetProvider, &ctx, &mut subnet).await;

    assert!(run_after_is_due(&pool).await);
    assert_gateway_job(&pool, gateway_id).await;
}

struct GatewayWait {
    ctx: Ctx,
    subnet: Resource<Spec, Status>,
}

#[async_trait::async_trait]
impl EngineProvider for GatewayWait {
    fn kind(&self) -> &str {
        "gateway"
    }

    async fn reconcile(&self, _: &mut EngineResource) -> EngineStep {
        // The gateway has read its subnet list. The subnet becomes ready
        // before this attempt commits a wait based on the old list.
        let mut subnet = self.subnet.clone();
        run(&SubnetProvider, &self.ctx, &mut subnet).await;
        assert_eq!(
            SubnetProvider.reconcile(&self.ctx, &mut subnet).await,
            Outcome::Done
        );
        EngineStep::Wait(Duration::from_secs(300))
    }

    async fn delete(&self, _: &mut EngineResource) -> EngineStep {
        unreachable!("the test only reconciles the gateway")
    }
}

#[tokio::test]
async fn a_wake_during_a_gateway_lease_reruns_after_wait() {
    let Some((_test, pool)) = setup().await else {
        return;
    };
    let (project, vpc_id) = insert_project_and_vpc(&pool).await;
    let gateway_id = insert_gateway(&pool, project, vpc_id).await;
    let queue = Queue::new(&pool);
    let job = queue
        .enqueue(&gateway_job(gateway_id))
        .await
        .expect("gateway job");
    sqlx::query("update jobs set attempts = 2 where id = $1")
        .bind(job.id)
        .execute(&pool)
        .await
        .expect("existing retry attempts");
    let mut registry = Registry::new();
    registry.register(Box::new(GatewayWait {
        ctx: ctx_for(&pool, &FakeSdn::new()),
        subnet: new_subnet(&pool, project, "sub-1", spec_for(vpc_id, None)).await,
    }));
    let reconciler = Reconciler::new(pool.clone(), queue.clone(), registry);

    let outcome = reconciler.run_once().await.expect("gateway attempt");
    assert!(matches!(
        outcome,
        Some(ReconcileOutcome::Waiting { run_after }) if run_after > OffsetDateTime::now_utc()
    ));

    let rerun = queue
        .claim(&WorkerId::generate(), Duration::from_secs(60))
        .await
        .expect("claim")
        .expect("gateway job is due immediately after waiting");
    assert_eq!(rerun.id, job.id);
    assert_eq!(rerun.attempts, 0);
    let pending: Vec<Uuid> = sqlx::query_scalar(
        "select id from operations where resource_id = $1 and status = 'queued'",
    )
    .bind(gateway_id)
    .fetch_all(&pool)
    .await
    .expect("pending gateway operations");
    assert_eq!(pending, [rerun.operation_id.expect("wake operation")]);
}
