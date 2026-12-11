//! Regressions for gateway teardown when task logs and pool visibility diverge.

use super::*;
use crate::teardown::{DestroyAttempt, awaiting_proof};

const MISSING_TASK: &str = r#"{"upid":"no such task"}"#;

fn replacement_checks() -> [Call; 4] {
    [
        Call::FindVmid(STALE, Some("node-2")),
        Call::State("running", None),
        Call::SetNets(false),
        Call::FindVmid(STALE, Some("node-2")),
    ]
}

async fn recover(f: &Fixture, host: uuid::Uuid) {
    sqlx::query("update hosts set maintenance = false, agent_seen_at = now() where id = $1")
        .bind(host)
        .execute(&f.pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn failed_create_with_config_outside_pool_keeps_the_active_vmid() {
    let Some(f) = Fixture::new([
        Call::Ensure("node-1", false),
        Call::Create("node-1"),
        Call::Task("vzcreate", Some("disk cleanup failed")),
        // A locked config still holds the ID outside the pool.
        Call::FindVmid(ACTIVE, None),
    ])
    .await
    else {
        return;
    };
    let host = f.host_with_storage("node-1").await;
    f.subnet("10.10.40.0/24", "vneta", false).await;
    let mut r = f.resource().await;
    assert!(matches!(f.reconcile(&mut r).await,
        Outcome::Wait(reason, _) if reason.as_str().starts_with("R7 ")));

    let mut deleting = f.resource().await;
    assert!(
        matches!(GatewayProvider.delete(&f.ctx(), &mut deleting).await, Outcome::Wait(reason, _) if reason.as_str().starts_with("R4\' settling until"))
    );
    assert_eq!(deleting.status.pending_create_vmids, Some(vec![ACTIVE]));
    assert_eq!(f.placement().await, Some((Some(ACTIVE as i32), Some(host))));
    assert_eq!(reserved(&f).await, [ACTIVE as i32]);
    f.pve.assert_finished();
}

#[tokio::test]
async fn failed_outgoing_create_with_config_outside_pool_stays_reserved() {
    let Some(f) = Fixture::new(
        [
            Call::Ensure("node-1", false),
            Call::Create("node-1"),
            Call::Task("vzcreate", None),
            Call::Task("vzcreate", None),
            Call::Ensure("node-2", false),
            Call::Create("node-2"),
            Call::Task("vzcreate", Some("OK")),
            Call::FindVmid(STALE, Some("node-2")),
            Call::State("running", None),
            Call::FindVmid(STALE, Some("node-2")),
            Call::Task("vzcreate", Some("firewall cleanup failed")),
            // A failed create can leave a locked config invisible to this lookup.
            Call::FindVmid(ACTIVE, None),
        ]
        .into_iter()
        .chain(replacement_checks()),
    )
    .await
    else {
        return;
    };
    let old = f.host_with_storage("node-1").await;
    f.subnet("10.10.40.0/24", "vneta", false).await;
    let mut r = f.resource().await;
    assert!(matches!(f.reconcile(&mut r).await, Outcome::Wait(..)));
    f.host_with_storage("node-2").await;
    f.put_in_maintenance(old).await;
    assert_eq!(f.reconcile(&mut r).await, watching());

    recover(&f, old).await;
    assert_eq!(f.reconcile(&mut r).await, watching());
    assert_eq!(r.status.pending_create_vmids, Some(vec![ACTIVE]));
    assert_eq!(stored_pair(&f).await.0, Some(ACTIVE as i32));
    assert_eq!(reserved(&f).await, [ACTIVE as i32, STALE as i32]);
    f.pve.assert_finished();
}

#[tokio::test]
async fn pool_entry_disappears_while_destroy_is_still_running() {
    let Some((f, _, mut r)) = built([
        Call::FindVmid(STALE, Some("node-2")),
        Call::State("stopped", None),
        Call::DestroyVmidOn(STALE, "node-2"),
        Call::TaskOn("node-2", "vzdestroy", None),
        Call::FindVmid(STALE, None),
        Call::TaskOn("node-2", "vzdestroy", None),
        Call::TaskError("vzdestroy", 400, MISSING_TASK),
        Call::FindVmid(STALE, None),
        Call::FindVmid(STALE, None),
        Call::Occupancy(STALE, VmidOccupancy::Free),
        Call::FindVmid(STALE, None),
        Call::Occupancy(STALE, VmidOccupancy::Free),
    ])
    .await
    else {
        return;
    };
    seed_stale(&f).await;
    f.host("node-2").await;
    assert_eq!(clean(&f, &mut r.status).await, Ok(()));
    let checkpoint = f.status().await.removals;
    assert!(matches!(
        checkpoint.get(&STALE),
        Some(DestroyAttempt::Running(_))
    ));
    assert!(f.pve.find_lxc(STALE).await.unwrap().is_none());

    // Across a worker restart, neither the running task nor its missing log is proof.
    let mut deleting = f.resource().await;
    assert!(matches!(
        GatewayProvider.delete(&f.ctx(), &mut deleting).await,
        Outcome::Wait(..)
    ));
    assert_eq!(f.status().await.removals, checkpoint);
    assert!(
        matches!(GatewayProvider.delete(&f.ctx(), &mut deleting).await,
        Outcome::Wait(reason, _) if reason.as_str().starts_with("R7 settling until"))
    );
    assert_eq!(
        f.status().await.removals.get(&STALE),
        Some(&DestroyAttempt::Submitting)
    );
    assert_eq!(stored_pair(&f).await.0, Some(STALE as i32));

    let mut ctx = f.ctx();
    ctx.test_now =
        Some(f.status().await.unproven_since[&STALE].0 + crate::quarantine::INTENT_SETTLE);
    let mut reloaded = f.status().await;
    clean_stale(
        &ctx,
        f.id,
        &mut reloaded,
        Instant::now(),
        CleanupMode::Delete,
    )
    .await
    .unwrap();
    assert_eq!(stored_pair(&f).await.0, None);
    assert_eq!(reserved(&f).await, [ACTIVE as i32, STALE as i32]);
    f.pve.assert_finished();
}

#[tokio::test]
async fn recorded_destroy_ok_allows_release_after_host_loss_when_occupancy_is_free() {
    let Some((f, _, mut r)) = built([
        Call::FindVmid(STALE, Some("node-2")),
        Call::State("stopped", None),
        Call::DestroyVmidOn(STALE, "node-2"),
        Call::TaskOn("node-2", "vzdestroy", Some("OK")),
        Call::Occupancy(STALE, VmidOccupancy::Occupied),
        Call::OccupancyError(STALE),
        Call::Occupancy(STALE, VmidOccupancy::Free),
        Call::FindVmid(STALE, None),
        Call::FindVmid(ACTIVE, Some("node-1")),
        Call::State("stopped", None),
        Call::DestroyVmid(ACTIVE),
        Call::Task("vzdestroy", Some("OK")),
        Call::Occupancy(ACTIVE, VmidOccupancy::Free),
        Call::FindVmid(ACTIVE, None),
    ])
    .await
    else {
        return;
    };
    seed_stale(&f).await;
    let old = f.host("node-2").await;
    assert_eq!(clean(&f, &mut r.status).await, Ok(()));
    assert_eq!(reserved(&f).await, [ACTIVE as i32, STALE as i32]);
    let checkpoint = f.status().await.removals;
    assert!(matches!(
        checkpoint.get(&STALE),
        Some(DestroyAttempt::Succeeded(_))
    ));

    sqlx::query("delete from hosts where id = $1")
        .bind(old)
        .execute(&f.pool)
        .await
        .unwrap();
    let mut deleting = f.resource().await;
    assert_eq!(
        GatewayProvider.delete(&f.ctx(), &mut deleting).await,
        awaiting_proof()
    );
    assert_eq!(f.status().await.removals, checkpoint);
    assert_eq!(reserved(&f).await, [ACTIVE as i32, STALE as i32]);

    assert_eq!(
        GatewayProvider.delete(&f.ctx(), &mut deleting).await,
        Outcome::Done
    );
    assert_eq!(stored_pair(&f).await, (None, None));
    assert!(f.status().await.removals.is_empty());
    assert!(reserved(&f).await.is_empty());
    f.pve.assert_finished();
}

#[tokio::test]
async fn fallback_missing_destroy_log_never_creates_or_starts_on_the_outgoing_node() {
    let Some((f, old, mut r)) = built([
        Call::Ensure("node-2", false),
        Call::FindVmid(STALE, None),
        Call::FindVmid(ACTIVE, Some("node-1")),
        Call::State("stopped", None),
        Call::FindVmid(STALE, None),
        Call::FindVmid(ACTIVE, Some("node-1")),
        Call::State("stopped", None),
        Call::DestroyVmid(ACTIVE),
        Call::TaskError("vzdestroy", 400, MISSING_TASK),
        Call::FindVmid(ACTIVE, Some("node-1")),
        Call::FindVmid(ACTIVE, Some("node-1")),
        Call::State("stopped", Some("destroyed")),
        Call::Ensure("node-2", false),
        Call::FindVmid(STALE, None),
    ])
    .await
    else {
        return;
    };
    seed_stale(&f).await;
    let new = f.host_with_storage("node-2").await;
    f.put_in_maintenance(old).await;
    assert_eq!(f.reconcile(&mut r).await, old_host_unreachable());
    assert_eq!(f.placement().await, Some((Some(ACTIVE as i32), Some(new))));

    recover(&f, old).await;
    assert_eq!(f.reconcile(&mut r).await, awaiting_proof());
    assert_eq!(
        f.pve.find_lxc(ACTIVE).await.unwrap().unwrap().node,
        "node-1"
    );
    let mut reloaded = f.resource().await;
    assert!(matches!(f.reconcile(&mut reloaded).await,
        Outcome::Wait(reason, _) if reason.as_str().starts_with("S4 ") && reason.as_str().contains("locked")));
    assert_ne!(reloaded.phase, nephos_core::resource::Phase::Ready);
    assert_eq!(f.config_version(new).await, 0);
    assert_eq!(f.pve.created().len(), 1);
    assert_eq!(reserved(&f).await, [ACTIVE as i32, STALE as i32]);
    f.pve.assert_finished();
}

#[tokio::test]
async fn wrong_node_after_create_never_starts_or_reports_ready() {
    let Some((f, _, mut r)) = built([
        Call::FindVmid(ACTIVE, None),
        // The request encountered a container that became visible on the wrong node.
        Call::CreateAlreadyExists("node-1"),
        Call::FindVmid(ACTIVE, Some("node-2")),
        Call::State("stopped", None),
    ])
    .await
    else {
        return;
    };
    assert!(matches!(f.reconcile(&mut r).await, Outcome::Wait(..)));
    assert_ne!(r.phase, nephos_core::resource::Phase::Ready);
    assert!(!r.status.created);
    f.pve.assert_finished();
}

#[tokio::test]
async fn stale_status_404_keeps_replacement_ready_on_consecutive_watches() {
    let Some(f) = Fixture::new([
        Call::Ensure("node-1", false),
        Call::CreateResponseLost,
        Call::Ensure("node-2", false),
        Call::Create("node-2"),
        Call::Task("vzcreate", Some("OK")),
        Call::FindVmid(ACTIVE, None),
        Call::FindVmid(STALE, Some("node-2")),
        Call::State("running", None),
        Call::FindVmid(STALE, Some("node-2")),
    ])
    .await
    else {
        return;
    };
    let old = f.host_with_storage("node-1").await;
    f.subnet("10.10.40.0/24", "vneta", false).await;
    let mut r = f.resource().await;
    assert!(matches!(f.reconcile(&mut r).await, Outcome::Wait(..)));
    f.host_with_storage("node-2").await;
    f.put_in_maintenance(old).await;
    assert_eq!(f.reconcile(&mut r).await, watching());

    recover(&f, old).await;
    for _ in 0..2 {
        f.pve.push(
            [
                Call::FindVmid(ACTIVE, Some("node-1")),
                Call::StateError(404),
            ]
            .into_iter()
            .chain(replacement_checks()),
        );
        assert_eq!(f.reconcile(&mut r).await, watching());
        assert_eq!(r.phase, nephos_core::resource::Phase::Ready);
    }
    f.pve.push([
        Call::FindVmid(ACTIVE, Some("node-1")),
        Call::StateError(404),
    ]);
    assert!(matches!(
        GatewayProvider.delete(&f.ctx(), &mut r).await,
        Outcome::Wait(..)
    ));
    assert_eq!(f.pve.set_nets().len(), 2);
    assert_eq!(reserved(&f).await, [ACTIVE as i32, STALE as i32]);
    f.pve.assert_finished();
}

#[tokio::test]
async fn failed_last_subnet_stop_is_rechecked_after_the_gateway_moves() {
    let Some((f, old, mut r)) = built(
        [
            Call::FindVmid(ACTIVE, Some("node-1")),
            Call::State("running", None),
            Call::SetNets(true),
            Call::Stop(true),
            Call::Task("vzstop", None),
            Call::Task("vzstop", None),
            Call::Ensure("node-2", false),
            Call::Create("node-2"),
            Call::Task("vzcreate", Some("OK")),
            Call::FindVmid(STALE, Some("node-2")),
            Call::State("running", None),
            Call::FindVmid(STALE, Some("node-2")),
            Call::Task("vzstop", Some("stop failed")),
            Call::FindVmid(ACTIVE, Some("node-1")),
            Call::State("running", None),
            Call::Stop(true),
            Call::Task("vzstop", Some("OK")),
            Call::DestroyVmid(ACTIVE),
            Call::Task("vzdestroy", Some("OK")),
            Call::Occupancy(ACTIVE, VmidOccupancy::Free),
            Call::FindVmid(ACTIVE, None),
        ]
        .into_iter()
        .chain(replacement_checks()),
    )
    .await
    else {
        return;
    };
    sqlx::query("update resources set deleting_at = now() where name = 'vneta'")
        .execute(&f.pool)
        .await
        .unwrap();
    assert_eq!(
        f.reconcile(&mut r).await,
        crate::task::task_wait(crate::task::TaskKind::Stop)
    );
    assert_eq!(r.status.task, Some(ct_upid("vzstop").to_string()));

    f.subnet("10.10.41.0/24", "vnetb", false).await;
    f.host_with_storage("node-2").await;
    f.put_in_maintenance(old).await;
    assert_eq!(f.reconcile(&mut r).await, watching());
    assert!(r.status.stale_task.is_some());
    assert_eq!(reserved(&f).await, [ACTIVE as i32, STALE as i32]);

    recover(&f, old).await;
    assert_eq!(f.reconcile(&mut r).await, watching());
    assert_eq!(stored_pair(&f).await, (None, None));
    assert_eq!(reserved(&f).await, [STALE as i32]);
    assert_eq!(f.pve.set_nets().len(), 2);
    f.pve.assert_finished();
}

#[tokio::test]
async fn active_delete_requires_exact_ok_for_the_matching_destroy() {
    let Some((f, _, mut r)) = built([
        Call::FindVmid(ACTIVE, Some("node-1")),
        Call::State("stopped", None),
        Call::DestroyVmid(ACTIVE),
        Call::Task("vzdestroy", Some("WARNINGS: 1")),
        Call::FindVmid(ACTIVE, None),
        Call::FindVmid(ACTIVE, None),
    ])
    .await
    else {
        return;
    };
    assert_eq!(
        GatewayProvider.delete(&f.ctx(), &mut r).await,
        awaiting_proof()
    );
    assert_eq!(reserved(&f).await, [ACTIVE as i32]);
    assert!(matches!(GatewayProvider.delete(&f.ctx(), &mut r).await,
        Outcome::Wait(reason, _) if reason.as_str().starts_with("R7 settling until")));
    assert_eq!(reserved(&f).await, [ACTIVE as i32]);

    // A durable checkpoint for a different VMID cannot authorize this release.
    let mismatched = DestroyAttempt::Succeeded(destroy_upid("node-1", STALE).to_string());
    sqlx::query("update resources set status = jsonb_set(status, '{removals}', $2) where id = $1")
        .bind(f.id)
        .bind(Json(
            [(ACTIVE, mismatched)]
                .into_iter()
                .collect::<std::collections::BTreeMap<_, _>>(),
        ))
        .execute(&f.pool)
        .await
        .unwrap();
    assert!(matches!(GatewayProvider.delete(&f.ctx(), &mut r).await,
        Outcome::Wait(reason, _) if reason.as_str().starts_with("R7 settling until")));
    assert_eq!(reserved(&f).await, [ACTIVE as i32]);
    f.pve.assert_finished();
}

#[tokio::test]
async fn delete_rechecks_guards_after_a_preflight_refusal() {
    for refusal in [
        Call::DestroyRefused,
        Call::Destroy(false),
        Call::DestroyPreflightUnavailable,
    ] {
        let Some((f, _, mut r)) = built([
            Call::FindVmid(ACTIVE, Some("node-1")),
            Call::State("stopped", None),
            refusal,
            // After the tag or pool membership is restored, recheck the guest.
            Call::FindVmid(ACTIVE, Some("node-1")),
            Call::State("stopped", None),
            Call::DestroyVmid(ACTIVE),
            Call::Task("vzdestroy", Some("OK")),
            Call::Occupancy(ACTIVE, VmidOccupancy::Free),
            Call::FindVmid(ACTIVE, None),
        ])
        .await
        else {
            return;
        };
        let outcome = GatewayProvider.delete(&f.ctx(), &mut r).await;
        assert!(!f.status().await.removals.contains_key(&ACTIVE));
        assert!(matches!(outcome, Outcome::Wait(..)));
        assert_eq!(reserved(&f).await, [ACTIVE as i32]);

        let mut retry = f.resource().await;
        assert_eq!(
            GatewayProvider.delete(&f.ctx(), &mut retry).await,
            Outcome::Done
        );
        assert!(reserved(&f).await.is_empty());
        f.pve.assert_finished();
    }
}

#[tokio::test]
async fn delete_quarantines_an_absent_vmid_after_a_lost_response() {
    let Some((f, _, mut r)) = built([
        Call::FindVmid(ACTIVE, Some("node-1")),
        Call::State("stopped", None),
        Call::DestroyError(503, "delete response unavailable"),
        Call::FindVmid(ACTIVE, None),
        Call::FindVmid(ACTIVE, None),
        Call::Occupancy(ACTIVE, VmidOccupancy::Free),
        Call::FindVmid(ACTIVE, None),
        Call::Occupancy(ACTIVE, VmidOccupancy::Free),
    ])
    .await
    else {
        return;
    };
    assert!(matches!(
        GatewayProvider.delete(&f.ctx(), &mut r).await,
        Outcome::Wait(..)
    ));
    assert_eq!(
        f.status().await.removals.get(&ACTIVE),
        Some(&DestroyAttempt::Submitting)
    );
    let since = f.status().await.unproven_since[&ACTIVE].0;
    let mut ctx = f.ctx();
    ctx.test_now = Some(since);
    assert!(
        matches!(GatewayProvider.delete(&ctx, &mut f.resource().await).await,
        Outcome::Wait(reason, _) if reason.as_str().starts_with("R7 settling until"))
    );
    ctx.test_now = Some(since + crate::quarantine::INTENT_SETTLE);
    assert_eq!(
        GatewayProvider.delete(&ctx, &mut f.resource().await).await,
        Outcome::Done
    );
    assert_eq!(reserved(&f).await, [ACTIVE as i32]);
    let quarantine: uuid::Uuid =
        sqlx::query_scalar("select gateway_id from quarantined_vmids where vmid = $1")
            .bind(ACTIVE as i32)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(quarantine, f.id);
    assert_eq!(f.placement().await.unwrap().0, None);
    f.pve.assert_finished();
}

#[tokio::test]
async fn a_node_change_after_status_read_blocks_start_and_ready() {
    let Some((f, _, mut r)) = built([
        Call::FindVmid(ACTIVE, Some("node-1")),
        Call::State("stopped", None),
        Call::FindVmid(ACTIVE, Some("node-2")),
        Call::FindVmid(ACTIVE, Some("node-1")),
        Call::State("running", None),
        Call::SetNets(false),
        Call::FindVmid(ACTIVE, Some("node-2")),
    ])
    .await
    else {
        return;
    };
    for _ in 0..2 {
        assert!(matches!(f.reconcile(&mut r).await, Outcome::Wait(..)));
        assert_ne!(r.phase, nephos_core::resource::Phase::Ready);
    }
    f.pve.assert_finished();
}
