//! Allocation, validation and idempotent reconcile tests.

use super::*;

#[tokio::test]
async fn full_reconcile_is_idempotent_and_creates_vnet_and_subnet() {
    let Some((_test, pool)) = setup().await else {
        return;
    };
    let (project, vpc_id) = insert_project_and_vpc(&pool).await;
    let provider = SubnetProvider;
    let sdn = FakeSdn::new();
    let ctx = Ctx {
        pool: pool.clone(),
        sdn: Box::new(sdn.clone()),
        range: "172.16.0.0/16".parse().unwrap(),
    };
    let mut r = subnet_resource(
        &pool,
        project,
        "sub-1",
        spec_for(vpc_id, None),
        at("2026-12-06T08:00:00Z"),
    )
    .await;

    // First run: allocate, then stage VNet + subnet, then apply and Ready.
    let mut step_count = 0;
    for _ in 0..10 {
        match provider.reconcile(&ctx, &mut r).await {
            Outcome::Done => break,
            Outcome::Progress(_) => {
                step_count += 1;
            }
            Outcome::Wait(..) => {
                // Simulate the batched applier reaching the apply ticket.
                apply_ticket(&pool).await;
            }
            other => panic!("unexpected outcome {other:?}"),
        }
    }
    assert!(step_count >= 3, "allocate, vnet, subnet steps ran");
    assert!(r.is_current());
    assert_eq!(r.phase, Phase::Ready);
    let cidr = r.status.cidr.as_deref().unwrap().to_owned();
    let vni = r.status.vni.unwrap();
    let vnet_id = r.status.vnet_id.as_deref().unwrap().to_owned();
    assert!(r.status.vnet_created);
    assert!(r.status.subnet_created);
    assert!(r.status.snat);
    assert!(requested_seq(&pool).await >= 1, "SDN apply was staged");
    assert!(
        sdn.vnets()
            .iter()
            .any(|(_, id, v, _)| id == &vnet_id && *v == vni as u32)
    );
    assert!(
        sdn.subnets()
            .iter()
            .any(|(v, c, _)| v == &vnet_id && c == &cidr)
    );

    // Second run: already at spec, nothing happens again (ARC-03).
    let applied = requested_seq(&pool).await;
    let before = r.clone();
    assert_eq!(provider.reconcile(&ctx, &mut r).await, Outcome::Done);
    assert_eq!(provider.reconcile(&ctx, &mut r).await, Outcome::Done);
    assert_eq!(r, before);
    assert_eq!(requested_seq(&pool).await, applied, "no second apply");

    // VNet and subnet were staged only once each.
    let vnets = sdn.vnets();
    assert_eq!(
        vnets.iter().filter(|(_, id, _, _)| id == &vnet_id).count(),
        1,
        "vnet staged once"
    );
}

#[tokio::test]
async fn two_subnets_get_non_overlapping_blocks() {
    let Some((_test, pool)) = setup().await else {
        return;
    };
    let (project, vpc_id) = insert_project_and_vpc(&pool).await;
    let provider = SubnetProvider;
    let sdn = FakeSdn::new();
    let ctx = Ctx {
        pool: pool.clone(),
        sdn: Box::new(sdn.clone()),
        range: "172.16.0.0/16".parse().unwrap(),
    };

    let mut r1 = subnet_resource(
        &pool,
        project,
        "sub-2",
        spec_for(vpc_id, None),
        at("2026-12-06T08:00:00Z"),
    )
    .await;
    let mut r2 = subnet_resource(
        &pool,
        project,
        "sub-3",
        spec_for(vpc_id, None),
        at("2026-12-06T08:00:01Z"),
    )
    .await;
    for r in [&mut r1, &mut r2] {
        for _ in 0..10 {
            if matches!(provider.reconcile(&ctx, r).await, Outcome::Done) {
                break;
            }
        }
    }
    let c1 = r1.status.cidr.as_deref().unwrap().to_owned();
    let c2 = r2.status.cidr.as_deref().unwrap().to_owned();
    assert_ne!(c1, c2, "two subnets must not overlap");
    let n1: Ipv4Net = c1.parse().unwrap();
    let n2: Ipv4Net = c2.parse().unwrap();
    assert!(n1.addr().octets()[2] >= RESERVED_OCTETS, "not reserved");
    assert!(n2.addr().octets()[2] >= RESERVED_OCTETS, "not reserved");
    // VNIs differ too (derived from third octet).
    assert_ne!(r1.status.vni, r2.status.vni);
}

#[tokio::test]
async fn chosen_free_block_is_honored() {
    let Some((_test, pool)) = setup().await else {
        return;
    };
    let (project, vpc_id) = insert_project_and_vpc(&pool).await;
    let provider = SubnetProvider;
    let sdn = FakeSdn::new();
    let ctx = Ctx {
        pool: pool.clone(),
        sdn: Box::new(sdn.clone()),
        range: "172.16.0.0/16".parse().unwrap(),
    };
    let mut r = subnet_resource(
        &pool,
        project,
        "sub-11",
        spec_for(vpc_id, Some("172.16.10.0/24")),
        at("2026-12-06T08:00:00Z"),
    )
    .await;
    for _ in 0..10 {
        if matches!(provider.reconcile(&ctx, &mut r).await, Outcome::Done) {
            break;
        }
    }
    assert_eq!(r.status.cidr.as_deref().unwrap(), "172.16.10.0/24");
    assert_eq!(r.status.vni, Some(10));
}

#[tokio::test]
async fn chosen_taken_block_is_rejected() {
    let Some((_test, pool)) = setup().await else {
        return;
    };
    let (project, vpc_id) = insert_project_and_vpc(&pool).await;
    let provider = SubnetProvider;
    let sdn = FakeSdn::new();
    let ctx = Ctx {
        pool: pool.clone(),
        sdn: Box::new(sdn.clone()),
        range: "172.16.0.0/16".parse().unwrap(),
    };
    // First subnet takes 172.16.10.0/24.
    let mut r1 = subnet_resource(
        &pool,
        project,
        "sub-12",
        spec_for(vpc_id, Some("172.16.10.0/24")),
        at("2026-12-06T08:00:00Z"),
    )
    .await;
    for _ in 0..10 {
        if matches!(provider.reconcile(&ctx, &mut r1).await, Outcome::Done) {
            break;
        }
    }
    // Second subnet asks for the same block: rejected.
    let mut r2 = subnet_resource(
        &pool,
        project,
        "sub-13",
        spec_for(vpc_id, Some("172.16.10.0/24")),
        at("2026-12-06T08:00:01Z"),
    )
    .await;
    let mut got_error = false;
    for _ in 0..10 {
        match provider.reconcile(&ctx, &mut r2).await {
            Outcome::Done => break,
            Outcome::Failed(_) => {
                got_error = true;
                break;
            }
            Outcome::Progress(_) => {}
            Outcome::Wait(_, _) => {}
        }
    }
    assert!(got_error, "the taken block must be refused");
}

#[tokio::test]
async fn retry_after_lost_status_write_adopts_the_held_row() {
    let Some((_test, pool)) = setup().await else {
        return;
    };
    let (project, vpc_id) = insert_project_and_vpc(&pool).await;
    let provider = SubnetProvider;
    let sdn = FakeSdn::new();
    let ctx = ctx_for(&pool, &sdn);
    let mut r = subnet_resource(
        &pool,
        project,
        "sub-1",
        spec_for(vpc_id, None),
        at("2026-12-06T08:00:00Z"),
    )
    .await;
    assert!(matches!(
        provider.reconcile(&ctx, &mut r).await,
        Outcome::Progress(_)
    ));
    let first = r.status.clone();
    // Another subnet is created meanwhile, then the status write is lost.
    let mut other = subnet_resource(
        &pool,
        project,
        "sub-2",
        spec_for(vpc_id, None),
        at("2026-12-06T08:00:01Z"),
    )
    .await;
    run(&provider, &ctx, &mut other).await;
    r.status = Status::default();
    assert!(matches!(
        provider.reconcile(&ctx, &mut r).await,
        Outcome::Progress(_)
    ));
    assert_eq!(r.status, first, "the held /24, VNI and VNet id are adopted");
}

#[tokio::test]
async fn chosen_vni_is_honored_without_a_cidr() {
    let Some((_test, pool)) = setup().await else {
        return;
    };
    let (project, vpc_id) = insert_project_and_vpc(&pool).await;
    let sdn = FakeSdn::new();
    let ctx = ctx_for(&pool, &sdn);
    let mut spec = spec_for(vpc_id, None);
    spec.vni = Some(5000);
    let mut r = subnet_resource(&pool, project, "sub-1", spec, at("2026-12-06T08:00:00Z")).await;
    run(&SubnetProvider, &ctx, &mut r).await;
    assert_eq!(r.status.vni, Some(5000));
}

#[tokio::test]
async fn vni_of_a_vpc_is_refused() {
    let Some((_test, pool)) = setup().await else {
        return;
    };
    let (project, vpc_id) = insert_project_and_vpc(&pool).await; // vrf_vni 1000
    let sdn = FakeSdn::new();
    let ctx = ctx_for(&pool, &sdn);
    let mut spec = spec_for(vpc_id, None);
    spec.vni = Some(1000);
    let mut r = subnet_resource(&pool, project, "sub-1", spec, at("2026-12-06T08:00:00Z")).await;
    assert!(matches!(
        SubnetProvider.reconcile(&ctx, &mut r).await,
        Outcome::Failed(_)
    ));
}

#[tokio::test]
async fn derived_vni_that_collides_with_a_chosen_one_moves_to_the_next_block() {
    let Some((_test, pool)) = setup().await else {
        return;
    };
    let (project, vpc_id) = insert_project_and_vpc(&pool).await;
    let sdn = FakeSdn::new();
    let ctx = ctx_for(&pool, &sdn);
    // a far-away /24 with the chosen VNI 4: the one the first free /24
    // (172.16.4.0/24) would derive
    let mut spec = spec_for(vpc_id, Some("172.16.20.0/24"));
    spec.vni = Some(4);
    let mut a = new_subnet(&pool, project, "sub-a", spec).await;
    run(&SubnetProvider, &ctx, &mut a).await;
    let mut b = new_subnet(&pool, project, "sub-b", spec_for(vpc_id, None)).await;
    run(&SubnetProvider, &ctx, &mut b).await;
    assert_eq!(b.status.cidr.as_deref(), Some("172.16.5.0/24"));
    assert_eq!(b.status.vni, Some(5));
    assert_eq!(b.phase, Phase::Ready);
}

#[tokio::test]
async fn validate_rejects_a_block_outside_the_vpc_range() {
    let Some((_test, pool)) = setup().await else {
        return;
    };
    let ctx = ctx_for(&pool, &FakeSdn::new());
    let ok = spec_for(ResourceId::new(), Some("172.16.10.0/24"));
    assert!(SubnetProvider.validate(&ctx, &ok, None).await.is_ok());
    let out = spec_for(ResourceId::new(), Some("10.0.5.0/24"));
    assert!(SubnetProvider.validate(&ctx, &out, None).await.is_err());
}

#[tokio::test]
async fn validate_rejects_immutable_changes() {
    let Some((_test, pool)) = setup().await else {
        return;
    };
    let ctx = ctx_for(&pool, &FakeSdn::new());
    let old = spec_for(ResourceId::new(), Some("172.16.10.0/24"));
    let mut new = old.clone();
    new.snat = !new.snat;
    assert!(
        SubnetProvider
            .validate(&ctx, &new, Some(&old))
            .await
            .is_ok()
    );
    new.cidr = Some("172.16.11.0/24".to_owned());
    assert!(
        SubnetProvider
            .validate(&ctx, &new, Some(&old))
            .await
            .is_err()
    );
    let mut new = old.clone();
    new.vni = Some(77);
    assert!(
        SubnetProvider
            .validate(&ctx, &new, Some(&old))
            .await
            .is_err()
    );
    let mut new = old.clone();
    new.vpc_id = ResourceId::new();
    assert!(
        SubnetProvider
            .validate(&ctx, &new, Some(&old))
            .await
            .is_err()
    );
}
