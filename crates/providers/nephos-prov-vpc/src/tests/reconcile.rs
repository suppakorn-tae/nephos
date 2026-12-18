//! Reconcile and delete tests against a fake SDN and a test database.

use super::*;

#[tokio::test]
async fn validate_accepts_valid_names_and_rejects_invalid() {
    let provider = VpcProvider;
    let ctx = make_ctx(Box::new(FakeSdn::new()));
    assert!(
        provider
            .validate(
                &ctx,
                &VpcSpec {
                    name: "prod-vpc".to_owned(),
                    range: None
                },
                None
            )
            .await
            .is_ok()
    );
    assert!(
        provider
            .validate(
                &ctx,
                &VpcSpec {
                    name: "a".to_owned(),
                    range: None
                },
                None
            )
            .await
            .is_ok()
    );
    assert!(
        provider
            .validate(
                &ctx,
                &VpcSpec {
                    name: "".to_owned(),
                    range: None
                },
                None
            )
            .await
            .is_err()
    );
    assert!(
        provider
            .validate(
                &ctx,
                &VpcSpec {
                    name: "Bad Name".to_owned(),
                    range: None
                },
                None
            )
            .await
            .is_err()
    );
    assert!(
        provider
            .validate(
                &ctx,
                &VpcSpec {
                    name: "-web".to_owned(),
                    range: None
                },
                None
            )
            .await
            .is_err()
    );
    // A valid /16 range is accepted.
    assert!(
        provider
            .validate(
                &ctx,
                &VpcSpec {
                    name: "prod-vpc".to_owned(),
                    range: Some("172.16.0.0/16".to_owned())
                },
                None
            )
            .await
            .is_ok()
    );
    // A non-/16 range is rejected.
    assert!(
        provider
            .validate(
                &ctx,
                &VpcSpec {
                    name: "prod-vpc".to_owned(),
                    range: Some("172.16.4.0/24".to_owned())
                },
                None
            )
            .await
            .is_err()
    );
    let _ = provider;
}

#[tokio::test]
async fn reconcile_creates_zone_and_waits_for_ticket() {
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
    r.status.vrf_vni = Some(1000);

    // First call: assign zone
    let outcome = provider.reconcile(&ctx, &mut r).await;
    assert!(
        matches!(outcome, Outcome::Progress(step) if step.name == "assign-zone"),
        "first step should be assign-zone, got {outcome:?}"
    );
    assert!(r.status.sdn_zone.is_some(), "SDN zone should be assigned");

    // Second call: create zone
    let outcome = provider.reconcile(&ctx, &mut r).await;
    assert!(
        matches!(outcome, Outcome::Progress(step) if step.name == "create-zone"),
        "second step should be create-zone, got {outcome:?}"
    );

    // Third call: take an SDN apply ticket and wait for the applier.
    let outcome = provider.reconcile(&ctx, &mut r).await;
    assert!(
        matches!(outcome, Outcome::Wait(ref reason, _) if reason.as_str() == "sdn apply"),
        "should wait for SDN apply, got {outcome:?}"
    );
    assert!(
        !r.status.ready,
        "ready must not be set until the ticket is applied"
    );
    assert!(
        r.status.apply_ticket.is_some(),
        "an apply ticket must be taken"
    );
    let ticket = r.status.apply_ticket.unwrap();

    // The applier has not applied yet: resume still waits.
    let outcome = provider.reconcile(&ctx, &mut r).await;
    assert!(matches!(outcome, Outcome::Wait(..)));
    assert!(!r.status.ready);

    // Simulate the applier applying everything up to the ticket.
    sqlx::query("UPDATE sdn_apply SET applied_seq = $1 WHERE id = 1")
        .bind(ticket)
        .execute(&pool)
        .await
        .expect("mark applied");

    // The zone is applied: the VPC is ready, and the gateway child step
    // runs (its rows hang off the `vpcs` row, written once the zone exists
    // as the API or the allocate step would).
    insert_vpc_rows(
        &pool,
        &r,
        r.status.sdn_zone.as_deref().expect("zone assigned"),
        1000,
    )
    .await
    .expect("insert the VPC rows");
    let outcome = provider.reconcile(&ctx, &mut r).await;
    assert!(
        matches!(outcome, Outcome::Progress(step) if step.name == "ensure-gateway"),
        "the applied VPC should ensure its gateway child, got {outcome:?}"
    );
    assert!(
        r.status.ready,
        "ready must be set once the ticket is applied"
    );
}

#[tokio::test]
async fn reconcile_step4_ready_resume_reaches_done() {
    // A VPC whose SDN apply was already applied (ready persisted) and whose
    // gateway child is already ensured must finish immediately on resume
    // instead of taking a new ticket.
    let Some((_test, pool)) = setup_db().await else {
        return;
    };
    let provider = VpcProvider;
    let sdn = Box::new(FakeSdn::new().with_zone("nxabc", Some(1000)));
    let mut ctx = make_ctx(sdn);
    ctx.pool = Some(pool.clone());
    let mut r = resource();
    insert_vpc_rows(&pool, &r, "nxabc", 1000).await.unwrap();
    r.status.vrf_vni = Some(1000);
    r.status.sdn_zone = Some("nxabc".to_owned());
    r.status.ready = true;
    // The recorded gateway id skips the gateway child step (NET-11).
    r.status.gateway_id = Some(Uuid::now_v7());

    let outcome = provider.reconcile(&ctx, &mut r).await;
    assert_eq!(
        outcome,
        Outcome::Done,
        "ready VPC should reach Done, got {outcome:?}"
    );
    assert!(
        r.status.apply_ticket.is_none(),
        "no ticket taken when already ready"
    );
}

#[tokio::test]
async fn reconcile_is_idempotent() {
    let Some((_test, pool)) = setup_db().await else {
        return;
    };
    let provider = VpcProvider;
    let sdn = Box::new(FakeSdn::new().with_zone("nxadopt", Some(1000)));
    let ctx = VpcCtx {
        sdn,
        pool: Some(pool.clone()),
        secrets: None,
        evpn_controller: crate::DEFAULT_EVPN_CONTROLLER.to_owned(),
    };
    let mut r = resource();
    r.status.vrf_vni = Some(1000);
    r.status.sdn_zone = Some("nxadopt".to_owned());
    insert_vpc_rows(&pool, &r, "nxadopt", 1000)
        .await
        .expect("insert the VPC rows");

    // The zone exists with a matching VRF, so reconcile adopts it and
    // takes a ticket, then waits for the applier.
    let mut waited = false;
    for _ in 0..10 {
        match provider.reconcile(&ctx, &mut r).await {
            Outcome::Done => break,
            Outcome::Wait(..) => {
                waited = true;
                break;
            }
            Outcome::Progress { .. } => {}
            other => panic!("unexpected outcome {other:?}"),
        }
    }
    assert!(waited, "should wait for the apply ticket");

    // Simulate the applier applying the ticket.
    let ticket = r
        .status
        .apply_ticket
        .expect("a ticket must have been taken");
    sqlx::query("UPDATE sdn_apply SET applied_seq = $1 WHERE id = 1")
        .bind(ticket)
        .execute(&pool)
        .await
        .expect("mark applied");

    // The applied VPC ensures its gateway child, then settles.
    let outcome = provider.reconcile(&ctx, &mut r).await;
    assert!(
        matches!(outcome, Outcome::Progress(step) if step.name == "ensure-gateway"),
        "the applied VPC should ensure its gateway child, got {outcome:?}"
    );
    let outcome = provider.reconcile(&ctx, &mut r).await;
    assert_eq!(outcome, Outcome::Done);
    assert!(r.status.ready);

    // Running again must not change anything (ARC-03).
    let before_status = r.status.clone();
    let outcome = provider.reconcile(&ctx, &mut r).await;
    assert_eq!(outcome, Outcome::Done);
    assert_eq!(
        r.status, before_status,
        "status must not change on re-reconcile (ARC-03)"
    );
}

#[tokio::test]
async fn delete_waits_for_the_removal_apply() {
    let Some((_test, pool)) = setup_db().await else {
        return;
    };
    let provider = VpcProvider;
    let sdn = Box::new(FakeSdn::new().with_zone("nxabcdef", Some(1000)));
    let ctx = VpcCtx {
        sdn,
        pool: Some(pool.clone()),
        secrets: None,
        evpn_controller: crate::DEFAULT_EVPN_CONTROLLER.to_owned(),
    };
    let mut r = resource();
    insert_vpc_rows(&pool, &r, "nxabcdef", 1000).await.unwrap();
    r.status.sdn_zone = Some("nxabcdef".to_owned());
    r.status.vrf_vni = Some(1000);
    r.status.ready = true;

    // First delete: zone is staged for removal, a delete ticket is taken.
    let outcome = provider.delete(&ctx, &mut r).await;
    assert!(
        matches!(outcome, Outcome::Wait(ref reason, _) if reason.as_str() == "sdn apply"),
        "delete should wait for the removal apply, got {outcome:?}"
    );
    assert!(
        r.status.delete_ticket.is_some(),
        "a delete ticket must be taken"
    );
    let ticket = r.status.delete_ticket.unwrap();

    // The zone is already gone; still waiting for the removal apply.
    let outcome = provider.delete(&ctx, &mut r).await;
    assert!(matches!(outcome, Outcome::Wait(..)));

    // Simulate the applier applying the removal.
    sqlx::query("UPDATE sdn_apply SET applied_seq = $1 WHERE id = 1")
        .bind(ticket)
        .execute(&pool)
        .await
        .expect("mark applied");

    // Now delete finishes.
    let outcome = provider.delete(&ctx, &mut r).await;
    assert_eq!(outcome, Outcome::Done);
    assert_eq!(
        r.status,
        VpcStatus::default(),
        "status must be reset after delete"
    );
}

#[tokio::test]
async fn existing_zone_is_adopted_with_matching_vrf() {
    let Some((_test, pool)) = setup_db().await else {
        return;
    };
    let provider = VpcProvider;
    let sdn = Box::new(FakeSdn::new().with_zone("nxadopt", Some(1000)));
    let ctx = VpcCtx {
        sdn,
        pool: Some(pool.clone()),
        secrets: None,
        evpn_controller: crate::DEFAULT_EVPN_CONTROLLER.to_owned(),
    };
    let mut r = resource();
    r.status.vrf_vni = Some(1000);
    r.status.sdn_zone = Some("nxadopt".to_owned());

    // Should not create a duplicate, should verify VRF matches: the
    // existing zone is adopted and we wait for the apply ticket.
    let outcome = provider.reconcile(&ctx, &mut r).await;
    assert!(
        matches!(outcome, Outcome::Wait(..)),
        "should adopt the existing zone and wait for apply, got {outcome:?}"
    );
    assert!(
        r.status.apply_ticket.is_some(),
        "an apply ticket must be taken"
    );
}

#[tokio::test]
async fn existing_zone_with_wrong_vrf_is_an_error() {
    let provider = VpcProvider;
    let sdn = Box::new(FakeSdn::new().with_zone("nxwrong", Some(9999)));
    let ctx = make_ctx(sdn);
    let mut r = resource();
    r.status.vrf_vni = Some(1000);
    r.status.sdn_zone = Some("nxwrong".to_owned());

    let outcome = provider.reconcile(&ctx, &mut r).await;
    assert!(
        matches!(outcome, Outcome::Failed { .. }),
        "mismatched VRF should fail, got {outcome:?}"
    );
}

// New SDN apply ticket tests.

#[tokio::test]
async fn ready_only_after_the_ticket_is_applied() {
    let Some((_test, pool)) = setup_db().await else {
        return;
    };
    let provider = VpcProvider;
    let sdn = Box::new(FakeSdn::new().with_zone("nxabc", Some(1000)));
    let ctx = VpcCtx {
        sdn,
        pool: Some(pool.clone()),
        secrets: None,
        evpn_controller: crate::DEFAULT_EVPN_CONTROLLER.to_owned(),
    };
    let mut r = resource();
    r.status.vrf_vni = Some(1000);
    r.status.sdn_zone = Some("nxabc".to_owned());
    insert_vpc_rows(&pool, &r, "nxabc", 1000)
        .await
        .expect("insert the VPC rows");

    // Step 4 takes a ticket and waits; ready is not set yet.
    let outcome = provider.reconcile(&ctx, &mut r).await;
    assert!(
        matches!(outcome, Outcome::Wait(ref reason, _) if reason.as_str() == "sdn apply"),
        "should wait for SDN apply, got {outcome:?}"
    );
    assert!(!r.status.ready);
    let ticket = r.status.apply_ticket.expect("a ticket must be taken");

    // Before the applier applies, a resume still waits.
    let outcome = provider.reconcile(&ctx, &mut r).await;
    assert!(matches!(outcome, Outcome::Wait(..)));
    assert!(!r.status.ready);

    // Simulate the applier applying up to the ticket.
    sqlx::query("UPDATE sdn_apply SET applied_seq = $1 WHERE id = 1")
        .bind(ticket)
        .execute(&pool)
        .await
        .expect("mark applied");

    // Now ready: the gateway child step runs, then the VPC settles.
    let outcome = provider.reconcile(&ctx, &mut r).await;
    assert!(
        matches!(outcome, Outcome::Progress(step) if step.name == "ensure-gateway"),
        "the applied VPC should ensure its gateway child, got {outcome:?}"
    );
    let outcome = provider.reconcile(&ctx, &mut r).await;
    assert_eq!(outcome, Outcome::Done);
    assert!(r.status.ready);
}

#[tokio::test]
async fn resume_after_lost_status_takes_a_new_ticket_and_still_finishes() {
    let Some((_test, pool)) = setup_db().await else {
        return;
    };
    let provider = VpcProvider;
    let sdn = Box::new(FakeSdn::new().with_zone("nxabc", Some(1000)));
    let ctx = VpcCtx {
        sdn,
        pool: Some(pool.clone()),
        secrets: None,
        evpn_controller: crate::DEFAULT_EVPN_CONTROLLER.to_owned(),
    };
    let mut r = resource();
    r.status.vrf_vni = Some(1000);
    r.status.sdn_zone = Some("nxabc".to_owned());
    insert_vpc_rows(&pool, &r, "nxabc", 1000)
        .await
        .expect("insert the VPC rows");

    // First reconcile: take a ticket and wait.
    let outcome = provider.reconcile(&ctx, &mut r).await;
    assert!(matches!(outcome, Outcome::Wait(..)));
    let first_ticket = r.status.apply_ticket.expect("a ticket must be taken");

    // Simulate a crash: the persisted status is lost, so apply_ticket is
    // gone but the zone is still staged.
    r.status.apply_ticket = None;
    r.status.ready = false;

    // Resume: takes a new ticket and waits again.
    let outcome = provider.reconcile(&ctx, &mut r).await;
    assert!(
        matches!(outcome, Outcome::Wait(ref reason, _) if reason.as_str() == "sdn apply"),
        "should wait for SDN apply again, got {outcome:?}"
    );
    let second_ticket = r.status.apply_ticket.expect("a new ticket must be taken");
    assert_ne!(
        second_ticket, first_ticket,
        "a new ticket must be taken after the status is lost"
    );

    // Simulate the applier applying up to the new ticket.
    sqlx::query("UPDATE sdn_apply SET applied_seq = $1 WHERE id = 1")
        .bind(second_ticket)
        .execute(&pool)
        .await
        .expect("mark applied");

    // Finishes: the gateway child step runs, then the VPC settles.
    let outcome = provider.reconcile(&ctx, &mut r).await;
    assert!(
        matches!(outcome, Outcome::Progress(step) if step.name == "ensure-gateway"),
        "the applied VPC should ensure its gateway child, got {outcome:?}"
    );
    let outcome = provider.reconcile(&ctx, &mut r).await;
    assert_eq!(outcome, Outcome::Done);
    assert!(r.status.ready);
}

#[tokio::test]
async fn delete_waits_for_the_removal_apply_twice_is_idempotent() {
    // Duplicate of delete_waits_for_the_removal_apply? No — this one
    // checks that re-running delete after the ticket is taken but before
    // the apply finishes does not take a second ticket.
    let Some((_test, pool)) = setup_db().await else {
        return;
    };
    let provider = VpcProvider;
    let sdn = Box::new(FakeSdn::new().with_zone("nxabcdef", Some(1000)));
    let ctx = VpcCtx {
        sdn,
        pool: Some(pool.clone()),
        secrets: None,
        evpn_controller: crate::DEFAULT_EVPN_CONTROLLER.to_owned(),
    };
    let mut r = resource();
    insert_vpc_rows(&pool, &r, "nxabcdef", 1000).await.unwrap();
    r.status.sdn_zone = Some("nxabcdef".to_owned());
    r.status.vrf_vni = Some(1000);
    r.status.ready = true;

    let outcome = provider.delete(&ctx, &mut r).await;
    assert!(matches!(outcome, Outcome::Wait(..)));
    let first_ticket = r
        .status
        .delete_ticket
        .expect("a delete ticket must be taken");

    // Re-running delete before the apply finishes must not take a new ticket.
    let outcome = provider.delete(&ctx, &mut r).await;
    assert!(matches!(outcome, Outcome::Wait(..)));
    assert_eq!(
        r.status.delete_ticket,
        Some(first_ticket),
        "delete must not take a second ticket (ARC-03)"
    );
}

#[tokio::test]
async fn a_failed_apply_shows_in_the_wait_reason() {
    let Some((_test, pool)) = setup_db().await else {
        return;
    };
    let provider = VpcProvider;
    let sdn = Box::new(FakeSdn::new().with_zone("nxabc", Some(1000)));
    let ctx = VpcCtx {
        sdn,
        pool: Some(pool.clone()),
        secrets: None,
        evpn_controller: crate::DEFAULT_EVPN_CONTROLLER.to_owned(),
    };
    let mut r = resource();
    r.status.vrf_vni = Some(1000);
    r.status.sdn_zone = Some("nxabc".to_owned());

    // Take a ticket and wait.
    let outcome = provider.reconcile(&ctx, &mut r).await;
    assert!(
        matches!(outcome, Outcome::Wait(ref reason, _) if reason.as_str() == "sdn apply"),
        "should wait for SDN apply, got {outcome:?}"
    );
    let _ticket = r.status.apply_ticket.expect("a ticket must be taken");

    // Simulate a failed apply.
    sqlx::query("UPDATE sdn_apply SET last_error = $1 WHERE id = 1")
        .bind("task failed")
        .execute(&pool)
        .await
        .expect("set last_error");

    // The wait reason should report the failure.
    let outcome = provider.reconcile(&ctx, &mut r).await;
    assert!(
        matches!(
            outcome,
            Outcome::Wait(ref reason, _)
                if reason.as_str() == "sdn apply failed, retrying: task failed"
        ),
        "wait reason should include the apply error, got {outcome:?}"
    );
    assert!(!r.status.ready);
}
