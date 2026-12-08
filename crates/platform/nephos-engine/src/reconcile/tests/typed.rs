//! Reconciler tests: typed providers through the adapter (create, resume, delete).

use super::typed_fakes::*;
use super::*;

/// One run takes the resource to `Done`: every step is committed (with the
/// typed status persisted after each), so the run ends fully applied and a
/// second run changes nothing (ARC-03).
#[tokio::test]
async fn typed_vpc_create_persists_status_after_each_step() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let id = insert_resource_with_spec_and_status(pool, "vpc", 2, 0, None, None, None).await;
    let (registry, vpc_log, _subnet_log, _vm_log) = typed_registry();
    let reconciler = Reconciler::new(pool.clone(), Queue::new(pool), registry);

    let outcome = reconciler.reconcile_resource(id).await.expect("reconcile");
    assert!(matches!(outcome, ReconcileOutcome::Current), "{outcome:?}");
    let (op,): (Uuid,) = sqlx::query_as("select id from operations where resource_id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("operation");
    assert_eq!(
        step_names(pool, op).await,
        ["assign-zone", "allocate-vrf", "ready"]
    );
    let r = read_resource(pool, id).await;
    let status: VpcStatus = serde_json::from_value(r.status.clone()).unwrap();
    assert_eq!(status.sdn_zone.as_deref(), Some("nxzone"));
    assert_eq!(status.vrf_vni, Some(1000));
    assert!(status.ready);
    assert!(r.is_current(), "observed_generation catches up");
    assert_eq!(vpc_log.get(), vec!["vpc-reconcile"; 3]);

    // Second run: already at spec, no step is recorded or provider call
    // made again (ARC-03).
    let outcome = reconciler.reconcile_resource(id).await.expect("reconcile");
    assert!(matches!(outcome, ReconcileOutcome::Current));
    assert_eq!(
        step_names(pool, op).await,
        ["assign-zone", "allocate-vrf", "ready"]
    );
    let r = read_resource(pool, id).await;
    let status: VpcStatus = serde_json::from_value(r.status).unwrap();
    assert!(status.ready);
    assert_eq!(
        vpc_log.get(),
        vec!["vpc-reconcile"; 3],
        "no provider call on re-run"
    );
}

#[tokio::test]
async fn typed_vpc_reconcile_is_idempotent_each_step_twice() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let id = insert_resource_with_spec_and_status(pool, "vpc", 2, 0, None, None, None).await;
    let (registry, vpc_log, _subnet_log, _vm_log) = typed_registry();
    let reconciler = Reconciler::new(pool.clone(), Queue::new(pool), registry);

    // Drive to Done.
    for _ in 0..5 {
        if matches!(
            reconciler.reconcile_resource(id).await.expect("reconcile"),
            ReconcileOutcome::Current
        ) {
            break;
        }
    }
    let before = read_resource(pool, id).await;
    let before_status: VpcStatus = serde_json::from_value(before.status.clone()).unwrap();
    let before_log = vpc_log.get();

    // Run twice more: the world is already at the spec, nothing happens again (ARC-03).
    let o1 = reconciler.reconcile_resource(id).await.expect("reconcile");
    let o2 = reconciler.reconcile_resource(id).await.expect("reconcile");
    assert!(matches!(o1, ReconcileOutcome::Current));
    assert!(matches!(o2, ReconcileOutcome::Current));
    let after = read_resource(pool, id).await;
    assert_eq!(after, before, "second run changes nothing (ARC-03)");
    let after_status: VpcStatus = serde_json::from_value(after.status).unwrap();
    assert_eq!(after_status, before_status);
    assert_eq!(
        vpc_log.get(),
        before_log,
        "no additional provider calls on re-reconcile (ARC-03)"
    );
}

/// The persisted `status` JSONB rehydrates the typed provider on resume:
/// the already-assigned zone is not assigned again, the run continues at
/// the next step and finishes, and no step is recorded twice.
#[tokio::test]
async fn typed_status_is_rehydrated_on_resume() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    // Generation 2, observed 1: the zone was already assigned in a previous
    // run and its status is durable in the `status` JSONB column.
    let id = insert_resource_with_spec_and_status(
        pool,
        "vpc",
        2,
        1,
        None,
        None, // spec: { "name": <generated> }
        Some(
            serde_json::to_value(&VpcStatus {
                sdn_zone: Some("nxzone".to_owned()),
                vrf_vni: None,
                ready: false,
            })
            .unwrap(),
        ),
    )
    .await;

    let (registry, vpc_log, _subnet_log, _vm_log) = typed_registry();
    let reconciler = Reconciler::new(pool.clone(), Queue::new(pool), registry);

    let outcome = reconciler.reconcile_resource(id).await.expect("reconcile");
    assert!(matches!(outcome, ReconcileOutcome::Current));
    let (op,): (Uuid,) = sqlx::query_as("select id from operations where resource_id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("operation");
    // The provider rehydrated `sdn_zone` from the persisted status and
    // skipped assign-zone: the run recorded exactly the remaining steps.
    assert_eq!(step_names(pool, op).await, ["allocate-vrf", "ready"]);
    assert_eq!(vpc_log.get(), vec!["vpc-reconcile", "vpc-reconcile"]);
    let r = read_resource(pool, id).await;
    let status: VpcStatus = serde_json::from_value(r.status.clone()).unwrap();
    assert_eq!(
        status.sdn_zone.as_deref(),
        Some("nxzone"),
        "rehydrated from DB"
    );
    assert_eq!(status.vrf_vni, Some(1000));
    assert!(status.ready);
    assert!(r.is_current());
}

/// Delete removes owned children before the parent (ARC-08), calls the
/// typed providers' `delete`, removes every row, and a re-run on the gone
/// resource is a no-op (ARC-03).
#[tokio::test]
async fn typed_delete_calls_provider_delete_children_first_and_is_idempotent() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let now = OffsetDateTime::now_utc();

    // Parent VPC with two subnet children.
    let parent_id = insert_resource_with_spec_and_status(
        pool,
        "vpc",
        1,
        1,
        Some(now),
        None, // spec: { "name": <generated> }
        None, // status: { "ready": false }
    )
    .await;
    let child1 = insert_resource_with_spec_and_status(
        pool, "subnet", 1, 1, None, None, // spec: { "vpc_id": ..., "snat": true }
        None, // status: { "ready": false }
    )
    .await;
    let child2 = insert_resource_with_spec_and_status(pool, "subnet", 1, 1, None, None, None).await;
    sqlx::query("update resources set parent_id = $1 where id = $2")
        .bind(parent_id)
        .bind(child1)
        .execute(pool)
        .await
        .expect("link child1");
    sqlx::query("update resources set parent_id = $1 where id = $2")
        .bind(parent_id)
        .bind(child2)
        .execute(pool)
        .await
        .expect("link child2");

    let (registry, vpc_log, subnet_log, _vm_log) = typed_registry();
    let reconciler = Reconciler::new(pool.clone(), Queue::new(pool), registry);

    let outcome = reconciler
        .reconcile_resource(parent_id)
        .await
        .expect("reconcile delete");
    assert!(matches!(outcome, ReconcileOutcome::Deleting));

    // Children deleted first (subnet-delete logged), then the parent
    // (vpc-delete).
    let mut calls = subnet_log.get();
    calls.extend(vpc_log.get());
    let parent_pos = calls.iter().position(|c| c == "vpc-delete");
    assert!(parent_pos.is_some(), "vpc-delete was called");
    let child_pos = calls.iter().position(|c| c == "subnet-delete");
    assert!(
        child_pos.is_some() && child_pos.unwrap() < parent_pos.unwrap(),
        "children deleted before parent"
    );

    // All rows gone.
    for id in [child1, child2, parent_id] {
        let exists: (bool,) =
            sqlx::query_as("select exists(select 1 from resources where id = $1)")
                .bind(id)
                .fetch_one(pool)
                .await
                .expect("check");
        assert!(!exists.0, "resource {id} removed");
    }

    // The delete is idempotent: re-running on the gone resource is a
    // no-op that calls no provider again (ARC-03).
    let before = vpc_log.get();
    let outcome = reconciler
        .reconcile_resource(parent_id)
        .await
        .expect("re-run on gone resource");
    assert!(matches!(outcome, ReconcileOutcome::Current));
    assert_eq!(
        vpc_log.get(),
        before,
        "no provider call on the gone resource"
    );
}
