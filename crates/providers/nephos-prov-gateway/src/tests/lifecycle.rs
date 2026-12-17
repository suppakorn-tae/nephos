//! Gateway VMID lifecycle regressions using a scripted Proxmox and an explicit clock.

use nephos_ipam::{VmidPurpose, allocate_vmid};

use super::*;
use crate::quarantine::INTENT_SETTLE;

mod mutation_gate;

pub(super) const FIRST: u32 = DEFAULT_VMID_MIN as u32;

pub(super) async fn fixture(calls: impl IntoIterator<Item = Call>) -> Option<Fixture> {
    let f = Fixture::new(calls).await?;
    f.host_with_storage("node-1").await;
    f.subnet("10.10.40.0/24", "vneta", false).await;
    Some(f)
}

pub(super) async fn delete(f: &Fixture, now: OffsetDateTime) -> Outcome {
    let mut ctx = f.ctx();
    ctx.test_now = Some(now);
    GatewayProvider.delete(&ctx, &mut f.resource().await).await
}

async fn reservation(f: &Fixture, vmid: u32) -> (String, Option<uuid::Uuid>, bool) {
    sqlx::query_as(
        "select v.purpose::text, q.gateway_id,
         exists (select from vpc_gateways where ct_vmid = v.vmid or stale_ct_vmid = v.vmid)
         from vmids v left join quarantined_vmids q using (vmid) where v.vmid = $1",
    )
    .bind(vmid as i32)
    .fetch_one(&f.pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn fresh_candidate_with_another_container_is_skipped_without_intent() {
    let Some(f) = fixture([
        Call::Ensure("node-1", false),
        Call::CreateAlreadyExists("node-1"),
    ])
    .await
    else {
        return;
    };
    let mut r = f.resource().await;
    assert!(
        matches!(f.reconcile(&mut r).await, Outcome::Wait(reason, _) if reason.as_str().starts_with("R1 "))
    );
    assert_eq!(f.placement().await.unwrap().0, None);
    assert_eq!(f.status().await.pending_create_vmids, None);
    assert_eq!(f.memory_mib().await, None);
    assert!(f.pve.created().is_empty());
    let reservations: i64 = sqlx::query_scalar("select count(*) from vmids")
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(reservations, 0);

    // The other container is gone. This gateway prepares a new candidate on retry.
    f.pve
        .push(create::create_and_start("node-1").into_iter().skip(1));
    assert_eq!(f.reconcile(&mut r).await, watching());
    assert_eq!(f.pve.created()[0].vmid, FIRST + 1);
    f.pve.assert_finished();
}

#[tokio::test]
async fn reserved_vmid_found_during_preflight_is_confirmed_without_new_intent() {
    let Some(f) = fixture([
        Call::Ensure("node-1", false),
        Call::Find(None),
        Call::CreateAlreadyExists("node-1"),
        Call::Find(Some("node-1")),
        Call::State("running", None),
        Call::SetNets(false),
        Call::Find(Some("node-1")),
    ])
    .await
    else {
        return;
    };
    f.seed_active_vmid().await;
    let mut r = f.resource().await;
    assert_eq!(f.reconcile(&mut r).await, watching());
    assert_eq!(r.status.ct_vmid, Some(FIRST));
    assert_eq!(f.status().await.pending_create_vmids, Some(Vec::new()));
    assert!(f.status().await.create_intent_since.is_empty());
    assert!(f.pve.created().is_empty());
    f.pve.assert_finished();
}

#[tokio::test]
async fn delete_quarantines_an_intent_after_a_crash_before_post() {
    let Some(f) = fixture([
        Call::Ensure("node-1", false),
        Call::CreateCrashBeforePost,
        Call::FindVmid(FIRST, None),
        Call::FindVmid(FIRST, None),
        Call::Occupancy(FIRST, VmidOccupancy::Free),
        Call::FindVmid(FIRST, None),
        Call::Occupancy(FIRST, VmidOccupancy::Free),
    ])
    .await
    else {
        return;
    };
    let now = OffsetDateTime::now_utc();
    let mut ctx = f.ctx();
    ctx.test_now = Some(now);
    let mut r = f.resource().await;
    let worker = tokio::spawn(async move { GatewayProvider.reconcile(&ctx, &mut r).await });
    assert!(worker.await.unwrap_err().is_panic());
    let status = f.status().await;
    assert_eq!(status.task, None);
    assert_eq!(status.pending_create_vmids, Some(vec![FIRST]));
    assert_eq!(status.create_intent_since[&FIRST].0, now);
    assert!(f.pve.created().is_empty());

    assert!(matches!(
        delete(&f, now + INTENT_SETTLE - Duration::from_secs(1)).await,
        Outcome::Wait(reason, delay)
            if reason.as_str().starts_with("R4' settling until") && delay == Duration::from_secs(1)
    ));
    assert_eq!(delete(&f, now + INTENT_SETTLE).await, Outcome::Done);
    assert_eq!(f.status().await.pending_create_vmids, Some(Vec::new()));
    assert_eq!(
        reservation(&f, FIRST).await,
        ("gateway".into(), Some(f.id), false)
    );
    assert_eq!(
        allocate_vmid(&f.pool, VmidPurpose::Gateway, DEFAULT_VMID_MIN)
            .await
            .unwrap(),
        DEFAULT_VMID_MIN + 1
    );
    f.pve.assert_finished();
}

#[tokio::test]
async fn a_delayed_container_on_a_quarantined_vmid_is_never_adopted_or_reused() {
    let Some(mut f) = fixture([
        Call::Ensure("node-1", false),
        Call::CreateResponseLost,
        Call::FindVmid(FIRST, None),
        Call::Occupancy(FIRST, VmidOccupancy::Free),
        Call::FindVmid(FIRST, None),
        Call::Occupancy(FIRST, VmidOccupancy::Free),
    ])
    .await
    else {
        return;
    };
    assert!(matches!(
        f.reconcile(&mut f.resource().await).await,
        Outcome::Wait(..)
    ));
    let settles = f.status().await.create_intent_since[&FIRST].0 + INTENT_SETTLE;
    assert_eq!(delete(&f, settles).await, Outcome::Done);

    // The delayed POST lands only after teardown. The old gateway has no slot to revisit.
    f.pve.push([Call::FindVmid(FIRST, Some("node-1"))]);
    assert!(f.pve.find_lxc(FIRST).await.unwrap().is_some());
    assert_eq!(delete(&f, settles).await, Outcome::Done);
    let old_gateway = f.id;
    let (vpc, project): (uuid::Uuid, uuid::Uuid) =
        sqlx::query_as("select parent_id, project_id from resources where id = $1")
            .bind(old_gateway)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    sqlx::query("delete from resources where id = $1")
        .bind(old_gateway)
        .execute(&f.pool)
        .await
        .unwrap();
    f.id = sqlx::query_scalar(
        "with gateway as (
             insert into resources (parent_id, project_id, kind, name)
             values ($1, $2, 'gateway', 'replacement') returning id, parent_id
         ) insert into vpc_gateways (id, vpc_id) select id, parent_id from gateway returning id",
    )
    .bind(vpc)
    .bind(project)
    .fetch_one(&f.pool)
    .await
    .unwrap();

    f.pve.push(create::create_and_start("node-1"));
    assert_eq!(f.reconcile(&mut f.resource().await).await, watching());
    assert_eq!(
        f.pve
            .created()
            .iter()
            .map(|req| req.vmid)
            .collect::<Vec<_>>(),
        [FIRST, FIRST + 1]
    );
    assert_eq!(
        reservation(&f, FIRST).await,
        ("gateway".into(), Some(old_gateway), false)
    );
    f.pve.assert_finished();
}

#[tokio::test]
async fn after_a_move_an_absent_stale_intent_is_quarantined_and_delete_finishes() {
    let Some(f) = fixture([
        Call::Ensure("node-1", false),
        Call::CreateResponseLost,
        Call::Ensure("node-2", false),
        Call::CreateResponseLost,
        Call::FindVmid(FIRST, None),
        Call::FindVmid(FIRST, None),
        Call::Occupancy(FIRST, VmidOccupancy::Free),
        Call::FindVmid(FIRST, None),
        Call::Occupancy(FIRST, VmidOccupancy::Free),
        Call::FindVmid(FIRST + 1, Some("node-2")),
        Call::State("stopped", None),
        Call::DestroyVmidOn(FIRST + 1, "node-2"),
        Call::TaskOn("node-2", "vzdestroy", Some("OK")),
        Call::Occupancy(FIRST + 1, VmidOccupancy::Free),
        Call::FindVmid(FIRST + 1, None),
    ])
    .await
    else {
        return;
    };
    assert!(matches!(
        f.reconcile(&mut f.resource().await).await,
        Outcome::Wait(..)
    ));
    let first_intent = f.status().await.create_intent_since[&FIRST];
    let old_host = f.placement().await.unwrap().1.unwrap();
    f.host_with_storage("node-2").await;
    f.set_host_alive(old_host, false).await;
    assert!(matches!(
        f.reconcile(&mut f.resource().await).await,
        Outcome::Wait(..)
    ));
    let status = f.status().await;
    assert_eq!(status.create_intent_since[&FIRST], first_intent);
    assert_eq!(status.pending_create_vmids, Some(vec![FIRST, FIRST + 1]));
    assert_eq!(reservation(&f, FIRST).await, ("gateway".into(), None, true));

    assert_eq!(
        delete(&f, first_intent.0 + INTENT_SETTLE).await,
        Outcome::Done
    );
    assert_eq!(
        reservation(&f, FIRST).await,
        ("gateway".into(), Some(f.id), false)
    );
    assert!(f.status().await.create_intent_since.is_empty());
    let stale: (Option<i32>, Option<String>) =
        sqlx::query_as("select stale_ct_vmid, stale_node from vpc_gateways where id = $1")
            .bind(f.id)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(stale, (None, None));
    f.pve.assert_finished();
}

#[tokio::test]
async fn delete_names_a_saved_create_task_even_after_the_settling_interval() {
    let Some(f) = fixture([
        Call::Ensure("node-1", false),
        Call::Create("node-1"),
        Call::Task("vzcreate", None),
        Call::Task("vzcreate", None),
        Call::Task("vzcreate", Some("OK")),
        Call::FindVmid(FIRST, Some("node-1")),
        Call::State("stopped", None),
        Call::DestroyVmid(FIRST),
        Call::Task("vzdestroy", Some("OK")),
        Call::Occupancy(FIRST, VmidOccupancy::Free),
        Call::FindVmid(FIRST, None),
    ])
    .await
    else {
        return;
    };
    assert!(matches!(
        f.reconcile(&mut f.resource().await).await,
        Outcome::Wait(..)
    ));
    let status = f.status().await;
    let task = status.task.unwrap();
    let settles = status.create_intent_since[&FIRST].0 + INTENT_SETTLE;
    assert!(matches!(delete(&f, settles).await,
        Outcome::Wait(reason, _) if reason.as_str() == format!("S2 task {task}")));
    assert_eq!(reservation(&f, FIRST).await, ("gateway".into(), None, true));

    assert_eq!(delete(&f, settles).await, Outcome::Done);
    let count: i64 = sqlx::query_scalar("select count(*) from vmids where vmid = $1")
        .bind(FIRST as i32)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
    f.pve.assert_finished();
}

#[tokio::test]
async fn a_legacy_fallback_intent_starts_settling_on_first_load() {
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
    f.seed_active_vmid().await;
    sqlx::query(
        "update resources set status = jsonb_build_object(
             'ct_vmid', $2::integer, 'fallback_vmid', $2::integer,
             'pending_create_vmids', jsonb_build_array($2::integer)
         ) where id = $1",
    )
    .bind(f.id)
    .bind(FIRST as i32)
    .execute(&f.pool)
    .await
    .unwrap();

    let loaded = OffsetDateTime::now_utc();
    assert!(matches!(delete(&f, loaded).await,
        Outcome::Wait(reason, _) if reason.as_str().starts_with("R3' ")));
    assert_eq!(f.status().await.create_intent_since[&FIRST].0, loaded);
    assert_eq!(delete(&f, loaded + INTENT_SETTLE).await, Outcome::Done);
    assert_eq!(f.status().await.fallback_vmid, None);
    assert_eq!(
        reservation(&f, FIRST).await,
        ("gateway".into(), Some(f.id), false)
    );
    f.pve.assert_finished();
}

#[tokio::test]
async fn fallback_rechecks_absence_after_the_create_task_ends() {
    let Some(f) = fixture([
        Call::FindVmid(FIRST, None),
        Call::Task("vzcreate", Some("OK")),
        Call::FindVmid(FIRST, None),
        Call::Occupancy(FIRST, VmidOccupancy::Free),
        Call::FindVmid(FIRST, Some("node-1")),
        Call::State("stopped", None),
        Call::DestroyVmid(FIRST),
        Call::Task("vzdestroy", Some("OK")),
        Call::Occupancy(FIRST, VmidOccupancy::Free),
        Call::FindVmid(FIRST, None),
    ])
    .await
    else {
        return;
    };
    f.seed_active_vmid().await;
    let now = OffsetDateTime::now_utc();
    let mut status = GatewayStatus {
        ct_vmid: Some(FIRST),
        task: Some(ct_upid("vzcreate").to_string()),
        pending_create_vmids: Some(vec![FIRST]),
        create_intent_since: [(FIRST, crate::quarantine::IntentSince(now - INTENT_SETTLE))].into(),
        fallback_vmid: Some(FIRST),
        ..GatewayStatus::default()
    };
    sqlx::query("update resources set status = $2 where id = $1")
        .bind(f.id)
        .bind(Json(&status))
        .execute(&f.pool)
        .await
        .unwrap();
    let mut ctx = f.ctx();
    ctx.test_now = Some(now);

    // Provision checked before fallback began polling the create task.
    assert!(ctx.pve.find_lxc(FIRST).await.unwrap().is_none());
    assert_eq!(
        crate::teardown::remove(
            &ctx,
            f.id,
            &mut status,
            FIRST,
            crate::teardown::Target::Fallback(None),
            std::time::Instant::now(),
        )
        .await,
        Ok(())
    );
    // The container arrived between the two S1 checks. Fallback can reuse
    // this reservation only after the normal destroy proof.
    assert_eq!(reservation(&f, FIRST).await, ("gateway".into(), None, true));
    assert!(!crate::creation::pending(&status, FIRST));
    f.pve.assert_finished();
}

#[tokio::test]
async fn status_and_delete_preflight_errors_never_write_a_submitting_marker() {
    let Some(f) = fixture([
        Call::FindVmid(FIRST, Some("node-1")),
        Call::StateError(503),
        Call::FindVmid(FIRST, Some("node-1")),
        Call::State("stopped", None),
        Call::DestroyPreflightUnavailable,
        Call::FindVmid(FIRST, Some("node-1")),
        Call::State("stopped", None),
        Call::DestroyVmid(FIRST),
        Call::Task("vzdestroy", Some("OK")),
        Call::Occupancy(FIRST, VmidOccupancy::Free),
        Call::FindVmid(FIRST, None),
    ])
    .await
    else {
        return;
    };
    f.seed_active_vmid().await;
    sqlx::raw_sql(
        "create function fail_submitting() returns trigger language plpgsql as $$
           begin raise exception 'wrote Submitting during preflight'; end $$;
         create trigger fail_submitting before update of status on resources
           for each row when (new.status->'removals' @> '{\"10000\":\"submitting\"}'::jsonb)
           execute function fail_submitting()",
    )
    .execute(&f.pool)
    .await
    .unwrap();
    let now = OffsetDateTime::now_utc();
    for _ in 0..2 {
        assert!(matches!(delete(&f, now).await,
            Outcome::Wait(reason, _) if reason.as_str().starts_with("R3' ")));
        assert!(f.status().await.removals.is_empty());
    }
    sqlx::query("drop trigger fail_submitting on resources")
        .execute(&f.pool)
        .await
        .unwrap();

    assert_eq!(delete(&f, now).await, Outcome::Done);
    f.pve.assert_finished();
}

#[tokio::test]
async fn legacy_slot_starts_r7_before_a_failed_first_lookup() {
    let Some(f) = Fixture::new([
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
    f.seed_active_vmid().await;
    let now = OffsetDateTime::now_utc();
    assert!(matches!(delete(&f, now).await,
        Outcome::Wait(reason, _) if reason.as_str().starts_with("R3' ")));
    assert_eq!(f.status().await.unproven_since[&FIRST].0, now);
    assert_eq!(reservation(&f, FIRST).await, ("gateway".into(), None, true));
    assert_eq!(delete(&f, now + INTENT_SETTLE).await, Outcome::Done);
    assert!(f.status().await.unproven_since.is_empty());
    assert_eq!(
        reservation(&f, FIRST).await,
        ("gateway".into(), Some(f.id), false)
    );
    f.pve.assert_finished();
}

#[tokio::test]
async fn stop_preflight_404_and_503_wait_without_a_destroy_submission() {
    let Some(f) = fixture([
        Call::FindVmid(FIRST, Some("node-1")),
        Call::State("running", None),
        Call::StopPreflightError(404),
        Call::FindVmid(FIRST, Some("node-1")),
        Call::State("running", None),
        Call::StopPreflightError(503),
        Call::FindVmid(FIRST, Some("node-1")),
        Call::State("running", None),
        Call::Stop(true),
        Call::Task("vzstop", Some("OK")),
        Call::DestroyVmid(FIRST),
        Call::Task("vzdestroy", Some("OK")),
        Call::Occupancy(FIRST, VmidOccupancy::Free),
        Call::FindVmid(FIRST, None),
    ])
    .await
    else {
        return;
    };
    f.seed_active_vmid().await;
    let now = OffsetDateTime::now_utc();
    for _ in 0..2 {
        assert!(matches!(delete(&f, now).await,
            Outcome::Wait(reason, _) if reason.as_str().starts_with("R3' ") && reason.as_str().contains("stop")));
        assert!(f.status().await.removals.is_empty());
    }
    assert_eq!(delete(&f, now).await, Outcome::Done);
    f.pve.assert_finished();
}

#[tokio::test]
async fn stale_create_is_polled_while_its_host_remains_in_maintenance() {
    let Some(f) = fixture([
        Call::Ensure("node-1", false),
        Call::Create("node-1"),
        Call::Task("vzcreate", None),
        Call::Task("vzcreate", Some("OK")),
        Call::FindVmid(FIRST, None),
        Call::Ensure("node-2", true),
        Call::FindVmid(FIRST, None),
        Call::Occupancy(FIRST, VmidOccupancy::Free),
        Call::FindVmid(FIRST, None),
        Call::Occupancy(FIRST, VmidOccupancy::Free),
    ])
    .await
    else {
        return;
    };
    let mut r = f.resource().await;
    assert!(matches!(f.reconcile(&mut r).await, Outcome::Wait(..)));
    let old = f.placement().await.unwrap().1.unwrap();
    f.host_with_storage("node-2").await;
    f.put_in_maintenance(old).await;
    f.set_host_alive(old, false).await;
    assert!(matches!(f.reconcile(&mut r).await, Outcome::Wait(..)));
    assert_eq!(super::stale::stored_pair(&f).await.0, Some(FIRST as i32));
    let since = f.status().await.create_intent_since[&FIRST].0;
    assert_eq!(delete(&f, since + INTENT_SETTLE).await, Outcome::Done);
    assert_eq!(
        reservation(&f, FIRST).await,
        ("gateway".into(), Some(f.id), false)
    );
    f.pve.assert_finished();
}

#[tokio::test]
async fn a_destroy_retry_cannot_prove_an_earlier_submission_finished() {
    let Some(f) = fixture([
        Call::FindVmid(FIRST, Some("node-1")),
        Call::State("stopped", None),
        Call::DestroyVmid(FIRST),
        Call::Task("vzdestroy", None),
        Call::Task("vzdestroy", Some("OK")),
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
    // This is the durable state if the worker stops on either side of the send.
    sqlx::query("update resources set status = $2 where id = $1")
        .bind(f.id)
        .bind(Json(GatewayStatus {
            ct_vmid: Some(FIRST),
            removals: [(FIRST, crate::teardown::DestroyAttempt::Submitting)].into(),
            ..GatewayStatus::default()
        }))
        .execute(&f.pool)
        .await
        .unwrap();
    let now = OffsetDateTime::now_utc();
    assert!(matches!(delete(&f, now).await, Outcome::Wait(..)));
    assert!(matches!(
        f.status().await.removals.get(&FIRST),
        Some(crate::teardown::DestroyAttempt::RunningUnproven(_))
    ));
    assert_eq!(delete(&f, now + INTENT_SETTLE).await, Outcome::Done);
    assert_eq!(
        reservation(&f, FIRST).await,
        ("gateway".into(), Some(f.id), false)
    );
    f.pve.assert_finished();
}
