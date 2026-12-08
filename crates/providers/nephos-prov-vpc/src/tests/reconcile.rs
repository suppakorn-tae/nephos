//! Reconcile and delete tests against a fake SDN.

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
async fn reconcile_creates_zone_and_marks_ready() {
    // Pre-allocate the VRF VNI (DB-backed in `allocate_vrf_vni_is_unique...`);
    // here we exercise the SDN zone steps with a fake SDN client.
    let provider = VpcProvider;
    let sdn = Box::new(FakeSdn::new());
    let sdn_count = sdn.clone();
    let ctx = make_ctx(sdn);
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

    // Third call: wait for apply
    let outcome = provider.reconcile(&ctx, &mut r).await;
    assert!(
        matches!(outcome, Outcome::Wait { .. }),
        "should wait for SDN apply, got {outcome:?}"
    );
    assert!(
        r.status.ready,
        "ready must be marked after issuing the apply"
    );
    let apply_once = sdn_count.apply_count().await;

    // Fourth call: resume sees `ready` already true and reaches Done
    // without re-issuing the apply (ARC-03, no endless wait).
    let outcome = provider.reconcile(&ctx, &mut r).await;
    assert_eq!(
        outcome,
        Outcome::Done,
        "resume should reach Done, got {outcome:?}"
    );
    assert_eq!(
        sdn_count.apply_count().await,
        apply_once,
        "apply must not be re-issued on resume"
    );
}

#[tokio::test]
async fn reconcile_step4_ready_resume_reaches_done() {
    // A VPC whose SDN apply was already issued (ready persisted) must
    // finish immediately on resume instead of waiting again.
    let provider = VpcProvider;
    let sdn = Box::new(FakeSdn::new().with_zone("nxabc", Some(1000)));
    let sdn_count = sdn.clone();
    let ctx = make_ctx(sdn);
    let mut r = resource();
    r.status.vrf_vni = Some(1000);
    r.status.sdn_zone = Some("nxabc".to_owned());
    r.status.ready = true;

    let outcome = provider.reconcile(&ctx, &mut r).await;
    assert_eq!(
        outcome,
        Outcome::Done,
        "ready VPC should reach Done, got {outcome:?}"
    );
    assert_eq!(
        sdn_count.apply_count().await,
        0,
        "apply must not be issued when already ready"
    );
}

#[tokio::test]
async fn reconcile_is_idempotent() {
    let provider = VpcProvider;
    let sdn = Box::new(FakeSdn::new());
    let ctx = make_ctx(sdn);
    let mut r = resource();
    r.status.vrf_vni = Some(1000);
    r.status.sdn_zone = Some("nxadopted".to_owned());

    // The zone exists with a matching VRF, so reconcile adopts it and
    // waits for apply.
    for _ in 0..10 {
        match provider.reconcile(&ctx, &mut r).await {
            Outcome::Done => break,
            Outcome::Wait { .. } => break,
            Outcome::Progress { .. } => {}
            other => panic!("unexpected outcome {other:?}"),
        }
    }

    let before_status = r.status.clone();
    // Running again must not change anything (ARC-03).
    let outcome = provider.reconcile(&ctx, &mut r).await;
    assert!(matches!(outcome, Outcome::Done | Outcome::Wait { .. }));
    assert_eq!(
        r.status, before_status,
        "status must not change on re-reconcile (ARC-03)"
    );
}

#[tokio::test]
async fn delete_removes_zone_and_resets_status() {
    let provider = VpcProvider;
    let sdn = Box::new(FakeSdn::new().with_zone("nxabcdef", Some(1000)));
    let ctx = make_ctx(sdn);
    let mut r = resource();
    r.status.sdn_zone = Some("nxabcdef".to_owned());
    r.status.vrf_vni = Some(1000);
    r.status.ready = true;
    r.phase = Phase::Ready;

    let outcome = provider.delete(&ctx, &mut r).await;
    assert!(
        matches!(outcome, Outcome::Progress(step) if step.name == "delete-zone"),
        "delete should progress with delete-zone, got {outcome:?}"
    );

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
    let provider = VpcProvider;
    let sdn = Box::new(FakeSdn::new().with_zone("nxadopted", Some(1000)));
    let ctx = make_ctx(sdn);
    let mut r = resource();
    r.status.vrf_vni = Some(1000);
    r.status.sdn_zone = Some("nxadopted".to_owned());

    // Should not create a duplicate, should verify VRF matches: the
    // existing zone is adopted and we move on to applying SDN.
    let outcome = provider.reconcile(&ctx, &mut r).await;
    assert!(
        matches!(outcome, Outcome::Wait { .. }),
        "should adopt the existing zone and wait for apply, got {outcome:?}"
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
