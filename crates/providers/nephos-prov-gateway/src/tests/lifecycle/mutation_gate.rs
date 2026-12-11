//! Placement-independent reads and bounded recovery for saved gateway work.

use super::*;
use crate::stale::StaleTask;
use crate::teardown::DestroyAttempt;

const OLD: u32 = FIRST + 1;

async fn seed(f: &Fixture, status: GatewayStatus, stale: Option<u32>) {
    if status.ct_vmid.is_some() {
        f.seed_active_vmid().await;
    }
    if let Some(vmid) = stale {
        sqlx::query("insert into vmids (vmid, purpose) values ($1, 'gateway')")
            .bind(vmid as i32)
            .execute(&f.pool)
            .await
            .unwrap();
        sqlx::query(
            "update vpc_gateways set stale_ct_vmid = $1, stale_node = 'node-2' where id = $2",
        )
        .bind(vmid as i32)
        .bind(f.id)
        .execute(&f.pool)
        .await
        .unwrap();
    }
    sqlx::query("update resources set status = $2 where id = $1")
        .bind(f.id)
        .bind(Json(status))
        .execute(&f.pool)
        .await
        .unwrap();
}

async fn reconcile(f: &Fixture, now: OffsetDateTime) -> Outcome {
    let mut ctx = f.ctx();
    ctx.test_now = Some(now);
    GatewayProvider
        .reconcile(&ctx, &mut f.resource().await)
        .await
}

#[tokio::test]
async fn regression_13_reconcile_polls_saved_tasks_without_placement_or_template() {
    let Some(f) = Fixture::new([
        Call::TaskOn("node-2", "vzdestroy", Some("OK")),
        Call::Occupancy(OLD, VmidOccupancy::Free),
        Call::FindVmid(OLD, None),
        Call::Task("vzcreate", None),
        Call::Task("vzcreate", Some("OK")),
        Call::EnsureError("node-1", 503, "template unavailable"),
        Call::FindVmid(FIRST, Some("node-1")),
        Call::State("running", None),
    ])
    .await
    else {
        return;
    };
    seed(
        &f,
        GatewayStatus {
            ct_vmid: Some(FIRST),
            task: Some(ct_upid("vzcreate").to_string()),
            removals: [(
                OLD,
                DestroyAttempt::Running(destroy_upid("node-2", OLD).to_string()),
            )]
            .into(),
            ..Default::default()
        },
        Some(OLD),
    )
    .await;
    let now = OffsetDateTime::now_utc();
    assert!(matches!(reconcile(&f, now).await,
        Outcome::Wait(reason, _) if reason.as_str() == "gateway container create"));
    let stale_reservations: i64 = sqlx::query_scalar("select count(*) from vmids where vmid = $1")
        .bind(OLD as i32)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(stale_reservations, 0);

    f.host_with_storage("node-1").await;
    assert!(matches!(reconcile(&f, now).await, Outcome::Wait(..)));
    assert_eq!(f.status().await.task, None);
    f.pve.assert_finished();

    let f = fixture([
        Call::TaskOn("node-2", "vzdestroy", Some("OK")),
        Call::Occupancy(OLD, VmidOccupancy::Free),
        Call::FindVmid(OLD, None),
        Call::EnsureError("node-1", 503, "template unavailable"),
    ])
    .await
    .unwrap();
    let task = destroy_upid("node-2", OLD).to_string();
    seed(
        &f,
        GatewayStatus {
            removals: [(OLD, DestroyAttempt::Running(task.clone()))].into(),
            ..Default::default()
        },
        Some(OLD),
    )
    .await;
    assert!(matches!(reconcile(&f, now).await, Outcome::Wait(..)));
    assert_eq!(
        f.status().await.removals[&OLD],
        DestroyAttempt::Succeeded(task)
    );
    assert_eq!(reservation(&f, OLD).await, ("gateway".into(), None, true));
    f.pve.assert_finished();
}

#[tokio::test]
async fn regression_14_stale_start_is_polled_in_maintenance_before_absence_checks() {
    let Some(f) = Fixture::new([
        Call::TaskOn("node-2", "vzstart", Some("start failed")),
        Call::FindVmid(OLD, None),
        Call::Occupancy(OLD, VmidOccupancy::Free),
        Call::FindVmid(OLD, None),
        Call::Occupancy(OLD, VmidOccupancy::Free),
        Call::FindVmid(FIRST, None),
        Call::Occupancy(FIRST, VmidOccupancy::Free),
        Call::FindVmid(FIRST, None),
        Call::Occupancy(FIRST, VmidOccupancy::Free),
    ])
    .await
    else {
        return;
    };
    let host = f.host("node-2").await;
    f.put_in_maintenance(host).await;
    let since = OffsetDateTime::now_utc();
    seed(
        &f,
        GatewayStatus {
            ct_vmid: Some(FIRST),
            stale_task: Some(StaleTask {
                vmid: OLD as i32,
                upid: ct_upid_on("node-2", "vzstart").to_string(),
            }),
            unproven_since: [
                (FIRST, crate::quarantine::IntentSince(since)),
                (OLD, crate::quarantine::IntentSince(since)),
            ]
            .into(),
            ..Default::default()
        },
        Some(OLD),
    )
    .await;
    assert_eq!(delete(&f, since + INTENT_SETTLE).await, Outcome::Done);
    assert_eq!(
        reservation(&f, OLD).await,
        ("gateway".into(), Some(f.id), false)
    );
    f.pve.assert_finished();
}

#[tokio::test]
async fn regression_15_unavailable_destroy_node_quarantines_after_guarded_absence() {
    let Some(f) = Fixture::new([
        Call::TaskError("vzdestroy", 595, "node no longer exists"),
        Call::FindVmid(FIRST, None),
        Call::TaskError("vzdestroy", 595, "node no longer exists"),
        Call::FindVmid(FIRST, None),
        Call::Occupancy(FIRST, VmidOccupancy::Free),
        Call::FindVmid(FIRST, None),
        Call::Occupancy(FIRST, VmidOccupancy::Free),
    ])
    .await
    else {
        return;
    };
    seed(
        &f,
        GatewayStatus {
            ct_vmid: Some(FIRST),
            removals: [(
                FIRST,
                DestroyAttempt::Running(destroy_upid("node-2", FIRST).to_string()),
            )]
            .into(),
            ..Default::default()
        },
        None,
    )
    .await;
    let now = OffsetDateTime::now_utc();
    assert!(matches!(delete(&f, now).await,
        Outcome::Wait(reason, _) if reason.as_str().starts_with("R7 settling")));
    assert_eq!(reservation(&f, FIRST).await, ("gateway".into(), None, true));
    assert_eq!(delete(&f, now + INTENT_SETTLE).await, Outcome::Done);
    assert_eq!(
        reservation(&f, FIRST).await,
        ("gateway".into(), Some(f.id), false)
    );
    f.pve.assert_finished();
}

#[tokio::test]
async fn regression_16_unreadable_delete_response_keeps_submitting_until_quarantine() {
    let Some(f) = Fixture::new([
        Call::FindVmid(FIRST, Some("node-1")),
        Call::State("stopped", None),
        Call::DestroyUnreadable,
        Call::FindVmid(FIRST, None),
        Call::Occupancy(FIRST, VmidOccupancy::Free),
        Call::FindVmid(FIRST, None),
        Call::Occupancy(FIRST, VmidOccupancy::Free),
    ])
    .await
    else {
        return;
    };
    f.seed_active_vmid().await;
    let now = OffsetDateTime::now_utc();
    assert!(matches!(delete(&f, now).await,
        Outcome::Wait(reason, _) if reason.as_str().starts_with("R7 ")));
    assert_eq!(
        f.status().await.removals[&FIRST],
        DestroyAttempt::Submitting
    );
    assert_eq!(delete(&f, now + INTENT_SETTLE).await, Outcome::Done);
    assert_eq!(
        reservation(&f, FIRST).await,
        ("gateway".into(), Some(f.id), false)
    );
    f.pve.assert_finished();
}

#[tokio::test]
async fn regression_17_created_legacy_intent_starts_clock_before_first_read() {
    let Some(f) = fixture([
        Call::FindVmidError(FIRST, 503),
        Call::FindVmid(FIRST, None),
        Call::Occupancy(FIRST, VmidOccupancy::Free),
        Call::FindVmid(FIRST, None),
        Call::Occupancy(FIRST, VmidOccupancy::Free),
    ])
    .await
    else {
        return;
    };
    seed(
        &f,
        GatewayStatus {
            ct_vmid: Some(FIRST),
            node: Some("node-1".into()),
            template: Some(VOLID.into()),
            created: true,
            pending_create_vmids: Some(vec![FIRST]),
            ..Default::default()
        },
        None,
    )
    .await;
    sqlx::query("update vpc_gateways set host_id = (select id from hosts) where id = $1")
        .bind(f.id)
        .execute(&f.pool)
        .await
        .unwrap();
    let now = OffsetDateTime::now_utc();
    assert!(matches!(reconcile(&f, now).await,
        Outcome::Wait(reason, _) if reason.as_str().starts_with("R3' ")));
    assert_eq!(f.status().await.create_intent_since[&FIRST].0, now);

    sqlx::query("update hosts set agent_seen_at = null")
        .execute(&f.pool)
        .await
        .unwrap();
    assert!(matches!(
        reconcile(&f, now + INTENT_SETTLE).await,
        Outcome::Wait(..)
    ));
    assert_eq!(
        reservation(&f, FIRST).await,
        ("gateway".into(), Some(f.id), false)
    );
    f.pve.assert_finished();
}

#[tokio::test]
async fn regression_18_unavailable_power_history_stops_the_visible_gateway_after_deadline() {
    let Some(f) = Fixture::new([
        Call::TaskError("vzstart", 595, "node no longer exists"),
        Call::FindVmid(OLD, Some("node-2")),
        Call::State("running", None),
        Call::Stop(true),
        Call::Task("vzstop", Some("OK")),
        Call::DestroyVmidOn(OLD, "node-2"),
        Call::TaskOn("node-2", "vzdestroy", Some("OK")),
        Call::Occupancy(OLD, VmidOccupancy::Free),
        Call::FindVmid(OLD, None),
    ])
    .await
    else {
        return;
    };
    f.host("node-2").await;
    let since = OffsetDateTime::now_utc();
    seed(
        &f,
        GatewayStatus {
            stale_task: Some(StaleTask {
                vmid: OLD as i32,
                upid: ct_upid("vzstart").to_string(),
            }),
            unproven_since: [(OLD, crate::quarantine::IntentSince(since))].into(),
            ..Default::default()
        },
        Some(OLD),
    )
    .await;

    assert_eq!(delete(&f, since + INTENT_SETTLE).await, Outcome::Done);
    f.pve.assert_finished();
}

#[tokio::test]
async fn regression_19_unavailable_destroy_history_retries_visible_gateway_without_release() {
    let Some(f) = Fixture::new([
        Call::TaskError("vzdestroy", 595, "node no longer exists"),
        Call::FindVmid(OLD, Some("node-2")),
        Call::State("stopped", None),
        Call::DestroyVmidOn(OLD, "node-2"),
        Call::TaskOn("node-2", "vzdestroy", Some("OK")),
        Call::FindVmid(OLD, None),
        Call::Occupancy(OLD, VmidOccupancy::Free),
        Call::FindVmid(OLD, None),
        Call::Occupancy(OLD, VmidOccupancy::Free),
    ])
    .await
    else {
        return;
    };
    f.host("node-2").await;
    let since = OffsetDateTime::now_utc();
    seed(
        &f,
        GatewayStatus {
            removals: [(
                OLD,
                DestroyAttempt::Running(destroy_upid("node-1", OLD).to_string()),
            )]
            .into(),
            unproven_since: [(OLD, crate::quarantine::IntentSince(since))].into(),
            ..Default::default()
        },
        Some(OLD),
    )
    .await;

    let now = since + INTENT_SETTLE;
    assert_eq!(delete(&f, now).await, crate::teardown::awaiting_proof());
    assert_eq!(reservation(&f, OLD).await, ("gateway".into(), None, true));
    assert_eq!(delete(&f, now).await, Outcome::Done);
    assert_eq!(
        reservation(&f, OLD).await,
        ("gateway".into(), Some(f.id), false)
    );
    f.pve.assert_finished();
}
