//! Apply-task tests.

use super::*;

#[tokio::test]
async fn ready_is_marked_only_after_the_apply_task_finished() {
    let Some((_test, pool)) = setup().await else {
        return;
    };
    let (project, vpc_id) = insert_project_and_vpc(&pool).await;
    let sdn = FakeSdn::new();
    let ctx = ctx_for(&pool, &sdn);
    let mut r = new_subnet(&pool, project, "sub-1", spec_for(vpc_id, None)).await;
    sdn.apply_runs_for(2);
    let mut waits = 0;
    loop {
        match SubnetProvider.reconcile(&ctx, &mut r).await {
            Outcome::Done => break,
            Outcome::Wait(..) => {
                waits += 1;
                assert_ne!(r.phase, Phase::Ready, "not Ready while the task runs");
                assert!(!r.is_current());
            }
            Outcome::Progress(_) => {}
            other => panic!("unexpected outcome {other:?}"),
        }
    }
    assert_eq!(waits, 3, "one wait for the issue, two for the running task");
    assert_eq!(sdn.applied_count(), 1, "the task is kept, not re-issued");
    assert_eq!(r.phase, Phase::Ready);
    assert!(r.status.apply_task.is_none() && !r.status.needs_apply);
    let settled = r.clone();
    assert_eq!(SubnetProvider.reconcile(&ctx, &mut r).await, Outcome::Done);
    assert_eq!(r, settled);
    assert_eq!(sdn.applied_count(), 1);
}

#[tokio::test]
async fn a_failed_apply_task_is_reported_and_applied_again_on_retry() {
    let Some((_test, pool)) = setup().await else {
        return;
    };
    let (project, vpc_id) = insert_project_and_vpc(&pool).await;
    let sdn = FakeSdn::new();
    let ctx = ctx_for(&pool, &sdn);
    let mut r = new_subnet(&pool, project, "sub-1", spec_for(vpc_id, None)).await;
    sdn.apply_task_fails(true);
    let mut failed = false;
    for _ in 0..12 {
        match SubnetProvider.reconcile(&ctx, &mut r).await {
            Outcome::Failed(_) => {
                failed = true;
                break;
            }
            Outcome::Done => panic!("Ready despite a failed apply"),
            _ => {}
        }
    }
    assert!(failed);
    assert!(r.status.needs_apply && r.status.apply_task.is_none());
    sdn.apply_task_fails(false);
    run(&SubnetProvider, &ctx, &mut r).await;
    assert_eq!(r.phase, Phase::Ready);
    assert_eq!(sdn.applied_count(), 2);
}

#[tokio::test]
async fn a_failing_recreate_waits_instead_of_failing() {
    let Some((_test, pool)) = setup().await else {
        return;
    };
    let (project, vpc_id) = insert_project_and_vpc(&pool).await;
    let sdn = FakeSdn::new();
    let ctx = ctx_for(&pool, &sdn);
    let mut r = new_subnet(&pool, project, "sub-1", spec_for(vpc_id, None)).await;
    run(&SubnetProvider, &ctx, &mut r).await;
    // the subnet vanishes, then the flag flips and Proxmox refuses
    let (vnet, cidr) = (
        r.status.vnet_id.clone().unwrap(),
        r.status.cidr.clone().unwrap(),
    );
    sdn.remove_subnet(&vnet, &cidr);
    sdn.fail_ensure_subnet(true);
    r.spec.snat = false;
    for _ in 0..4 {
        let out = SubnetProvider.reconcile(&ctx, &mut r).await;
        assert!(
            matches!(out, Outcome::Progress(_) | Outcome::Wait(..)),
            "never Failed, got {out:?}"
        );
    }
    assert!(matches!(
        SubnetProvider.reconcile(&ctx, &mut r).await,
        Outcome::Wait(..)
    ));
    // Proxmox recovers: the subnet is back with the new flag
    sdn.fail_ensure_subnet(false);
    run(&SubnetProvider, &ctx, &mut r).await;
    assert_eq!(sdn.subnets(), vec![(vnet, cidr, false)]);
    assert!(!r.status.recreating && !r.status.snat);
    assert_eq!(r.phase, Phase::Ready);
}

#[tokio::test]
async fn a_leftover_apply_task_does_not_count_as_the_removal_apply() {
    let Some((_test, pool)) = setup().await else {
        return;
    };
    let (project, vpc_id) = insert_project_and_vpc(&pool).await;
    let sdn = FakeSdn::new();
    let ctx = ctx_for(&pool, &sdn);
    let mut r = new_subnet(&pool, project, "sub-1", spec_for(vpc_id, None)).await;
    run(&SubnetProvider, &ctx, &mut r).await;
    // a create-time apply task is still recorded when the delete starts
    r.status.apply_task =
        Some("UPID:node-1:00000001:00000000:00000000:reloadnetwork::root@pam:".into());
    let lost = r.status.clone();
    // delete stages the subnet removal, then the status write is lost
    assert!(matches!(
        SubnetProvider.delete(&ctx, &mut r).await,
        Outcome::Progress(_)
    ));
    r.status = lost;
    let applied = sdn.applied_count();
    let mut done = false;
    for _ in 0..8 {
        if matches!(SubnetProvider.delete(&ctx, &mut r).await, Outcome::Done) {
            done = true;
            break;
        }
    }
    assert!(done);
    assert_eq!(sdn.applied_count(), applied + 1, "the removal is applied");
}
