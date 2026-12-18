//! Tests for the gateway child step (NET-11): every applied VPC gets its
//! gateway as a child resource and a reconcile job, exactly once.

use super::*;

/// A ready VPC with its database rows (project, `resources`, `vpcs`) in
/// place and a fake SDN that holds its zone.
async fn ready_vpc(pool: &PgPool) -> (VpcCtx, Resource<VpcSpec, VpcStatus>) {
    let mut r = resource();
    r.status.sdn_zone = Some("nxabc123".to_owned());
    r.status.vrf_vni = Some(1000);
    r.status.ready = true;
    insert_vpc_rows(pool, &r, "nxabc123", 1000)
        .await
        .expect("insert the VPC rows");
    let ctx = VpcCtx {
        sdn: Box::new(FakeSdn::new().with_zone("nxabc123", Some(1000))),
        pool: Some(pool.clone()),
        secrets: None,
        evpn_controller: crate::DEFAULT_EVPN_CONTROLLER.to_owned(),
    };
    (ctx, r)
}

#[tokio::test]
async fn ready_vpc_gets_one_gateway_child() {
    let Some((_test, pool)) = setup_db().await else {
        return;
    };
    let provider = VpcProvider;
    let (ctx, mut r) = ready_vpc(&pool).await;

    // The applied VPC's next step ensures its gateway child.
    let outcome = provider.reconcile(&ctx, &mut r).await;
    assert!(
        matches!(outcome, Outcome::Progress(step) if step.name == "ensure-gateway"),
        "the ready VPC should ensure its gateway child, got {outcome:?}"
    );
    let gateway = r.status.gateway_id.expect("the gateway id is recorded");

    // One child resource: kind gateway, named after the zone, owned by the
    // VPC ...
    let row: (String, String, Option<Uuid>) =
        sqlx::query_as("select kind, name, parent_id from resources where id = $1")
            .bind(gateway)
            .fetch_one(&pool)
            .await
            .expect("the gateway resources row");
    assert_eq!(row.0, "gateway");
    assert_eq!(row.1, "gw-nxabc123");
    assert_eq!(row.2, Some(r.id.as_uuid()));

    // ... and one vpc_gateways row pointing at it.
    let (count,): (i64,) = sqlx::query_as("select count(*) from vpc_gateways where vpc_id = $1")
        .bind(r.id.as_uuid())
        .fetch_one(&pool)
        .await
        .expect("count the gateway rows");
    assert_eq!(count, 1, "exactly one gateway per VPC");
    let (child_id,): (Uuid,) = sqlx::query_as("select id from vpc_gateways where vpc_id = $1")
        .bind(r.id.as_uuid())
        .fetch_one(&pool)
        .await
        .expect("the gateway row");
    assert_eq!(child_id, gateway);

    // The next reconcile settles the VPC.
    let outcome = provider.reconcile(&ctx, &mut r).await;
    assert_eq!(outcome, Outcome::Done);
    assert_eq!(
        r.status.tunnel_status.as_deref(),
        Some("skipped: no Cloudflare connection available")
    );
}

#[tokio::test]
async fn retry_does_not_create_a_second_gateway() {
    let Some((_test, pool)) = setup_db().await else {
        return;
    };
    let provider = VpcProvider;
    let (ctx, mut r) = ready_vpc(&pool).await;

    // First pass: the gateway child is created.
    let outcome = provider.reconcile(&ctx, &mut r).await;
    assert!(
        matches!(outcome, Outcome::Progress(step) if step.name == "ensure-gateway"),
        "the first pass should ensure the gateway child, got {outcome:?}"
    );
    let first = r.status.gateway_id.expect("the gateway id is recorded");

    // A crash before the status is persisted loses the recorded id but not
    // the rows: the retry must adopt the same gateway, not create a second.
    let mut retry = Resource::new(
        r.id,
        r.project_id,
        Kind::Vpc,
        "prod-vpc",
        None,
        spec(),
        VpcStatus::default(),
        Some(UserId::new()),
        at("2026-12-06T08:00:00Z"),
    )
    .expect("valid resource");
    retry.status.sdn_zone = Some("nxabc123".to_owned());
    retry.status.vrf_vni = Some(1000);
    retry.status.ready = true;

    let outcome = provider.reconcile(&ctx, &mut retry).await;
    assert!(
        matches!(outcome, Outcome::Progress(step) if step.name == "ensure-gateway"),
        "the retry should ensure the gateway child, got {outcome:?}"
    );
    assert_eq!(
        retry.status.gateway_id,
        Some(first),
        "the retry adopts the existing gateway"
    );

    // Still exactly one gateway child, and the dedupe key kept the retry
    // from queueing the job twice (ARC-03).
    let (rows,): (i64,) = sqlx::query_as("select count(*) from vpc_gateways where vpc_id = $1")
        .bind(r.id.as_uuid())
        .fetch_one(&pool)
        .await
        .expect("count the gateway rows");
    assert_eq!(rows, 1);
    let (jobs,): (i64,) = sqlx::query_as("select count(*) from jobs where dedupe_key = $1")
        .bind(format!("reconcile:gateway:{first}"))
        .fetch_one(&pool)
        .await
        .expect("count the jobs");
    assert_eq!(jobs, 1);
}

#[tokio::test]
async fn the_gateway_job_is_enqueued() {
    let Some((_test, pool)) = setup_db().await else {
        return;
    };
    let provider = VpcProvider;
    let (ctx, mut r) = ready_vpc(&pool).await;

    let outcome = provider.reconcile(&ctx, &mut r).await;
    assert!(
        matches!(outcome, Outcome::Progress(step) if step.name == "ensure-gateway"),
        "the ready VPC should ensure its gateway child, got {outcome:?}"
    );
    let gateway = r.status.gateway_id.expect("the gateway id is recorded");

    // The engine reconciles the new child through a job keyed exactly as
    // `create_default_resources` keys its jobs.
    let job: Option<(String, Option<Uuid>)> =
        sqlx::query_as("select job_type, resource_id from jobs where dedupe_key = $1")
            .bind(format!("reconcile:gateway:{gateway}"))
            .fetch_optional(&pool)
            .await
            .expect("read the job");
    let (job_type, resource_id) = job.expect("the gateway reconcile job must be queued");
    assert_eq!(job_type, "reconcile");
    assert_eq!(resource_id, Some(gateway));
}
