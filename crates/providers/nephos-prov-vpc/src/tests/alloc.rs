//! VRF VNI and zone allocation tests.

use super::*;

#[tokio::test]
async fn multiple_vpcs_per_project_get_unique_vrf_and_zone() {
    // DB-backed: simulates NET-14, several VPCs per project, each with
    // its own VRF and SDN zone. Skips without test Postgres.
    let Some((_test, pool)) = setup_db().await else {
        return;
    };
    let provider = VpcProvider;
    let sdn = Box::new(FakeSdn::new());
    let ctx = VpcCtx {
        sdn,
        pool: Some(pool.clone()),
        secrets: None,
        evpn_controller: crate::DEFAULT_EVPN_CONTROLLER.to_owned(),
    };

    // Insert the resource rows the vpcs rows hang off.
    let mut vpc1 = resource();
    vpc1.spec.name = "vpc-a".to_owned();
    let mut vpc2 = resource();
    vpc2.spec.name = "vpc-b".to_owned();

    insert_resource_row(&pool, vpc1.id, "vpc-a")
        .await
        .expect("insert vpc1");
    insert_resource_row(&pool, vpc2.id, "vpc-b")
        .await
        .expect("insert vpc2");

    // Both go through allocate-vrf and get different VRF VNIs.
    let z1 = provider.reconcile(&ctx, &mut vpc1).await;
    assert!(
        matches!(z1, Outcome::Progress(step) if step.name == "assign-zone"),
        "first step should be assign-zone"
    );
    let o1 = provider.reconcile(&ctx, &mut vpc1).await;
    assert!(
        matches!(o1, Outcome::Progress(step) if step.name == "allocate-vrf"),
        "second step should be allocate-vrf"
    );
    assert!(vpc1.status.vrf_vni.is_some());

    let z2 = provider.reconcile(&ctx, &mut vpc2).await;
    assert!(
        matches!(z2, Outcome::Progress(step) if step.name == "assign-zone"),
        "first step should be assign-zone"
    );
    let o2 = provider.reconcile(&ctx, &mut vpc2).await;
    assert!(
        matches!(o2, Outcome::Progress(step) if step.name == "allocate-vrf"),
        "second step should be allocate-vrf"
    );
    assert!(vpc2.status.vrf_vni.is_some());
    assert_ne!(
        vpc1.status.vrf_vni, vpc2.status.vrf_vni,
        "different VPCs must get different VRF VNIs"
    );
}

#[tokio::test]
async fn allocate_vrf_vni_is_unique_and_idempotent() {
    let Some((_test, pool)) = setup_db().await else {
        return;
    };
    let ctx = VpcCtx {
        sdn: Box::new(FakeSdn::new()),
        pool: Some(pool.clone()),
        secrets: None,
        evpn_controller: crate::DEFAULT_EVPN_CONTROLLER.to_owned(),
    };
    let id1 = ResourceId::new();
    let id2 = ResourceId::new();
    insert_resource_row(&pool, id1, "vpc-a")
        .await
        .expect("insert vpc1");
    insert_resource_row(&pool, id2, "vpc-b")
        .await
        .expect("insert vpc2");

    let vni1 = allocate_vrf_vni(&ctx, id1, "nxaaaaaa").await.expect("vni1");
    let vni2 = allocate_vrf_vni(&ctx, id2, "nxbbbbbb").await.expect("vni2");
    assert_ne!(vni1, vni2, "different VPCs get different VRF VNIs");

    // A retry returns the same VNI (read back from the row).
    let again1 = allocate_vrf_vni(&ctx, id1, "nxaaaaaa")
        .await
        .expect("vni1 again");
    assert_eq!(again1, vni1, "retry returns the held VNI (ARC-03)");
}

#[tokio::test]
async fn reconcile_adopts_the_row_the_api_wrote() {
    // DB-backed (issue #188, option A): the API's spec store writes the
    // `vpcs` row before the first reconcile. Reconcile adopts the stored
    // VNI and zone — it must not re-derive the zone, or the row and
    // Proxmox would disagree.
    let Some((_test, pool)) = setup_db().await else {
        return;
    };
    let provider = VpcProvider;
    let sdn = Box::new(FakeSdn::new());
    let ctx = VpcCtx {
        sdn,
        pool: Some(pool.clone()),
        secrets: None,
        evpn_controller: crate::DEFAULT_EVPN_CONTROLLER.to_owned(),
    };
    // The two hosts the zone's exit nodes come from.
    insert_host(&pool, "node-1", Some(105), true).await;
    insert_host(&pool, "node-2", Some(155), true).await;
    let mut r = resource();
    insert_resource_row(&pool, r.id, "adopted-vpc")
        .await
        .expect("insert resource");
    sqlx::query(
        "insert into vpcs (id, kind, vrf_vni, sdn_zone) values ($1, 'vpc', 1234, 'nxapi188')",
    )
    .bind(r.id.as_uuid())
    .execute(&pool)
    .await
    .expect("insert vpcs row");

    // Step 0 adopts both values from the row.
    let outcome = provider.reconcile(&ctx, &mut r).await;
    assert!(
        matches!(outcome, Outcome::Progress(step) if step.name == "adopt-allocation"),
        "should adopt the stored allocation, got {outcome:?}"
    );
    assert_eq!(r.status.sdn_zone.as_deref(), Some("nxapi188"));
    assert_eq!(r.status.vrf_vni, Some(1234));

    // The zone is created with the adopted id and VRF; the VNI is not
    // re-allocated.
    let outcome = provider.reconcile(&ctx, &mut r).await;
    assert!(
        matches!(outcome, Outcome::Progress(step) if step.name == "create-zone"),
        "should create the zone next, got {outcome:?}"
    );
    let (vni,): (i32,) = sqlx::query_as("select vrf_vni from vpcs where id = $1")
        .bind(r.id.as_uuid())
        .fetch_one(&pool)
        .await
        .expect("vpcs row");
    assert_eq!(vni, 1234, "the stored VNI must be kept");
}
