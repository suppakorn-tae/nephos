//! Apply-ticket tests: the provider takes a ticket after staging and waits for
//! the batched SDN applier (simulated here with SQL on `sdn_apply`).

use super::*;

fn wait_reason(outcome: &Outcome) -> Option<String> {
    match outcome {
        Outcome::Wait(reason, _) => Some(reason.as_str().to_owned()),
        _ => None,
    }
}

/// Reconcile `r` until it either waits for the apply ticket or reaches Done,
/// then return the ticket (if any).
async fn reconcile_to_ticket(ctx: &Ctx, r: &mut Resource<Spec, Status>) -> Option<i64> {
    for _ in 0..12 {
        match SubnetProvider.reconcile(ctx, r).await {
            Outcome::Wait(..) => return r.status.apply_ticket,
            Outcome::Done => return None,
            Outcome::Progress(_) => {}
            other => panic!("unexpected outcome {other:?}"),
        }
    }
    panic!("subnet did not reach a wait or Done");
}

#[tokio::test]
async fn ready_is_marked_only_after_the_ticket_is_applied() {
    let Some((_test, pool)) = setup().await else {
        return;
    };
    let (project, vpc_id) = insert_project_and_vpc(&pool).await;
    let sdn = FakeSdn::new();
    let ctx = ctx_for(&pool, &sdn);
    let mut r = new_subnet(&pool, project, "sub-1", spec_for(vpc_id, None)).await;

    // Reconcile stages the subnet and takes an apply ticket, then waits.
    let ticket = reconcile_to_ticket(&ctx, &mut r)
        .await
        .expect("a ticket must be taken");
    assert_ne!(r.phase, Phase::Ready, "not Ready while the ticket is open");
    assert!(!r.is_current());

    // The ticket is not applied yet: a resume still waits on "sdn apply".
    assert!(
        matches!(
            wait_reason(&SubnetProvider.reconcile(&ctx, &mut r).await),
            Some(reason) if reason == "sdn apply"
        ),
        "still waiting while the ticket is open"
    );

    // Simulate the applier reaching the ticket.
    sqlx::query("UPDATE sdn_apply SET applied_seq = $1 WHERE id = 1")
        .bind(ticket)
        .execute(&pool)
        .await
        .expect("mark applied");

    // Now the subnet is Ready: the ticket is cleared and needs_apply reset.
    assert_eq!(SubnetProvider.reconcile(&ctx, &mut r).await, Outcome::Done);
    assert_eq!(r.phase, Phase::Ready);
    assert_eq!(r.status.apply_ticket, None);
    assert!(!r.status.needs_apply);

    // Re-reconciling is the same result (ARC-03): no new ticket.
    let settled = r.clone();
    assert_eq!(SubnetProvider.reconcile(&ctx, &mut r).await, Outcome::Done);
    assert_eq!(r, settled);
    assert_eq!(r.status.apply_ticket, None);
}

#[tokio::test]
async fn a_failed_apply_shows_in_the_wait_reason_and_the_subnet_still_finishes() {
    let Some((_test, pool)) = setup().await else {
        return;
    };
    let (project, vpc_id) = insert_project_and_vpc(&pool).await;
    let sdn = FakeSdn::new();
    let ctx = ctx_for(&pool, &sdn);
    let mut r = new_subnet(&pool, project, "sub-1", spec_for(vpc_id, None)).await;

    // Take the ticket and wait.
    let ticket = reconcile_to_ticket(&ctx, &mut r)
        .await
        .expect("a ticket must be taken");

    // Simulate a failed apply: the applier records last_error. A failed apply
    // is retried by the applier, so it is a wait, not an operation failure.
    sqlx::query("UPDATE sdn_apply SET last_error = $1 WHERE id = 1")
        .bind("task failed")
        .execute(&pool)
        .await
        .expect("set last_error");

    assert!(
        matches!(
            wait_reason(&SubnetProvider.reconcile(&ctx, &mut r).await),
            Some(reason) if reason == "sdn apply failed, retrying: task failed"
        ),
        "the failed apply shows in the wait reason"
    );

    // Clear the failure and apply the ticket: the subnet still finishes.
    sqlx::query("UPDATE sdn_apply SET last_error = NULL, applied_seq = $1 WHERE id = 1")
        .bind(ticket)
        .execute(&pool)
        .await
        .expect("clear error and apply");
    run(&SubnetProvider, &ctx, &mut r).await;
    assert_eq!(r.phase, Phase::Ready);
    assert_eq!(r.status.apply_ticket, None);
    assert!(!r.status.needs_apply);
}

#[tokio::test]
async fn delete_waits_for_a_ticket_taken_after_the_removal() {
    let Some((_test, pool)) = setup().await else {
        return;
    };
    let (project, vpc_id) = insert_project_and_vpc(&pool).await;
    let sdn = FakeSdn::new();
    let ctx = ctx_for(&pool, &sdn);
    let mut r = new_subnet(&pool, project, "sub-1", spec_for(vpc_id, None)).await;
    run(&SubnetProvider, &ctx, &mut r).await;

    // Delete stages the subnet removal, then takes a ticket and waits for it.
    let mut waited = false;
    for _ in 0..8 {
        match SubnetProvider.delete(&ctx, &mut r).await {
            Outcome::Wait(..) => {
                waited = true;
                break;
            }
            Outcome::Done => break,
            Outcome::Progress(_) => {}
            other => panic!("unexpected delete outcome {other:?}"),
        }
    }
    assert!(waited, "delete must wait for the removal apply ticket");
    let ticket = r
        .status
        .apply_ticket
        .expect("a delete ticket must be taken");

    // The removal is staged but not yet applied: delete still waits.
    assert!(
        wait_reason(&SubnetProvider.delete(&ctx, &mut r).await).is_some(),
        "delete still waits while the removal ticket is open"
    );

    // Simulate the applier applying the removal ticket.
    sqlx::query("UPDATE sdn_apply SET applied_seq = $1 WHERE id = 1")
        .bind(ticket)
        .execute(&pool)
        .await
        .expect("mark removal applied");

    // Delete finishes: the ticket is cleared and the removal is recorded.
    let mut done = false;
    for _ in 0..8 {
        if matches!(SubnetProvider.delete(&ctx, &mut r).await, Outcome::Done) {
            done = true;
            break;
        }
    }
    assert!(done, "delete must finish once the ticket is applied");
    assert!(r.status.removal_applied, "the removal was applied");
    assert_eq!(r.status.apply_ticket, None);

    // Repeating delete is the same result and takes no new ticket.
    let settled = r.clone();
    assert_eq!(SubnetProvider.delete(&ctx, &mut r).await, Outcome::Done);
    assert_eq!(r, settled);
    assert_eq!(r.status.apply_ticket, None);
}

#[tokio::test]
async fn ten_subnet_creates_share_tickets_inside_one_apply() {
    let Some((_test, pool)) = setup().await else {
        return;
    };
    let (project, vpc_id) = insert_project_and_vpc(&pool).await;
    let sdn = FakeSdn::new();
    let ctx = ctx_for(&pool, &sdn);

    let mut subnets: Vec<_> = Vec::new();
    for i in 0..10 {
        subnets.push(new_subnet(&pool, project, &format!("sub-{i}"), spec_for(vpc_id, None)).await);
    }

    // Each subnet reconciles to its own apply-ticket wait, taking its own
    // ticket. Ten concurrent creates take ten tickets.
    let mut tickets = Vec::new();
    for r in &mut subnets {
        let ticket = reconcile_to_ticket(&ctx, r).await;
        assert!(
            ticket.is_some(),
            "every subnet must wait on an apply ticket"
        );
        tickets.push(ticket.unwrap());
    }
    assert_eq!(tickets.len(), 10);

    // One apply covering everything up to the highest ticket: set
    // applied_seq = requested_seq once, and all ten tickets are reached.
    let highest = requested_seq(&pool).await;
    sqlx::query("UPDATE sdn_apply SET applied_seq = $1 WHERE id = 1")
        .bind(highest)
        .execute(&pool)
        .await
        .expect("apply all tickets");

    // All ten subnets finish: applied >= every ticket.
    for r in &mut subnets {
        assert_eq!(SubnetProvider.reconcile(&ctx, r).await, Outcome::Done);
        assert_eq!(r.phase, Phase::Ready);
        assert_eq!(r.status.apply_ticket, None);
        assert!(!r.status.needs_apply);
    }
}
