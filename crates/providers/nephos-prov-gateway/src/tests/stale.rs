//! Gateway placement and stale container cleanup tests.

use std::time::Instant;

use crate::stale::{CleanupMode, clean_stale, old_host_unreachable};

use super::follow::built;
use super::*;

mod proof;
mod retry;

const ACTIVE: u32 = DEFAULT_VMID_MIN as u32;
const STALE: u32 = ACTIVE + 1;

pub(super) async fn stored_pair(f: &Fixture) -> (Option<i32>, Option<String>) {
    sqlx::query_as("select stale_ct_vmid, stale_node from vpc_gateways where id = $1")
        .bind(f.id)
        .fetch_one(&f.pool)
        .await
        .unwrap()
}

async fn reserved(f: &Fixture) -> Vec<i32> {
    sqlx::query_scalar("select vmid from vmids order by vmid")
        .fetch_all(&f.pool)
        .await
        .unwrap()
}

async fn seed_stale(f: &Fixture) {
    sqlx::query("insert into vmids (vmid, purpose) values ($1, 'gateway')")
        .bind(STALE as i32)
        .execute(&f.pool)
        .await
        .unwrap();
    sqlx::query("update vpc_gateways set stale_ct_vmid = $1, stale_node = 'node-2' where id = $2")
        .bind(STALE as i32)
        .bind(f.id)
        .execute(&f.pool)
        .await
        .unwrap();
}

async fn clean(f: &Fixture, status: &mut GatewayStatus) -> Result<(), Outcome> {
    clean_stale(
        &f.ctx(),
        f.id,
        status,
        Instant::now(),
        CleanupMode::Reconcile,
    )
    .await
}

#[tokio::test]
async fn a_move_takes_a_new_vmid_and_remembers_the_old_one() {
    let Some((f, old_host, mut r)) = built([
        Call::EnsureError("node-2", 503, "retry the template"),
        Call::Ensure("node-2", false),
        Call::FindVmidError(ACTIVE, 595),
        Call::FindVmid(STALE, None),
        Call::Create("node-2"),
        Call::Task("vzcreate", Some("OK")),
        Call::Find(Some("node-2")),
        Call::State("running", None),
        Call::Find(Some("node-2")),
        Call::Ensure("node-3", false),
        Call::FindVmid(ACTIVE, Some("node-1")),
        Call::FindVmid(STALE, Some("node-2")),
    ])
    .await
    else {
        return;
    };
    let new_host = f.host_with_storage("node-2").await;
    f.put_in_maintenance(old_host).await;

    assert!(matches!(f.reconcile(&mut r).await, Outcome::Wait(..)));
    assert!(!r.status.created);
    assert_eq!(r.status.ct_vmid, Some(STALE));
    assert_eq!(r.status.config_bumped_generation, None);
    assert_eq!(
        f.placement().await,
        Some((Some(STALE as i32), Some(new_host)))
    );
    assert_eq!(f.reconcile(&mut r).await, watching());
    assert_eq!(
        f.pve.created().iter().map(|c| c.vmid).collect::<Vec<_>>(),
        [ACTIVE, STALE]
    );
    assert_eq!(
        stored_pair(&f).await,
        (Some(ACTIVE as i32), Some("node-1".into()))
    );
    assert_eq!(reserved(&f).await, [ACTIVE as i32, STALE as i32]);
    f.host_with_storage("node-3").await;
    sqlx::query("update hosts set maintenance = pve_node <> 'node-3'")
        .execute(&f.pool)
        .await
        .unwrap();
    assert_eq!(f.reconcile(&mut r).await, old_host_unreachable());
    assert_eq!(r.status.ct_vmid, Some(STALE));
    assert_eq!(reserved(&f).await, [ACTIVE as i32, STALE as i32]);
    f.pve.assert_finished();
}

#[tokio::test]
async fn a_move_before_any_placement_keeps_the_vmid() {
    let Some(f) = Fixture::new([Call::Ensure("node-1", false)]).await else {
        return;
    };
    f.seed_active_vmid().await;
    let mut r = f.resource().await;
    assert!(matches!(f.reconcile(&mut r).await, Outcome::Wait(..)));
    let host = f.host("node-1").await;
    assert!(matches!(f.reconcile(&mut r).await, Outcome::Wait(..)));
    assert_eq!(f.placement().await, Some((Some(ACTIVE as i32), Some(host))));
    assert_eq!(stored_pair(&f).await, (None, None));
    assert_eq!(reserved(&f).await, [ACTIVE as i32]);
    f.pve.assert_finished();
}

#[tokio::test]
async fn the_stale_container_is_removed_once_its_host_is_healthy() {
    let Some((f, _, mut r)) = built([
        Call::FindVmid(STALE, Some("node-2")),
        Call::FindVmid(STALE, Some("node-2")),
        Call::State("stopped", None),
        Call::DestroyVmidOn(STALE, "node-2"),
        Call::TaskOn("node-2", "vzdestroy", Some("OK")),
        Call::Occupancy(STALE, VmidOccupancy::Free),
        Call::FindVmid(STALE, None),
    ])
    .await
    else {
        return;
    };
    seed_stale(&f).await;
    let old_host = f.host("node-2").await;
    f.put_in_maintenance(old_host).await;
    assert_eq!(clean(&f, &mut r.status).await, Ok(()));
    assert_eq!(stored_pair(&f).await.0, Some(STALE as i32));
    sqlx::query("update hosts set maintenance = false")
        .execute(&f.pool)
        .await
        .unwrap();
    assert_eq!(clean(&f, &mut r.status).await, Ok(()));
    assert_eq!(stored_pair(&f).await, (None, None));
    assert_eq!(reserved(&f).await, [ACTIVE as i32]);
    f.pve.assert_finished();
}

#[tokio::test]
async fn a_stale_container_on_an_unhealthy_host_is_left_alone() {
    let Some((f, _, mut r)) = built([
        Call::FindVmid(STALE, Some("node-2")),
        Call::FindVmidError(STALE, 404),
    ])
    .await
    else {
        return;
    };
    seed_stale(&f).await;
    assert_eq!(clean(&f, &mut r.status).await, Ok(()));
    assert_eq!(clean(&f, &mut r.status).await, Ok(()));
    assert_eq!(
        stored_pair(&f).await,
        (Some(STALE as i32), Some("node-2".into()))
    );
    assert_eq!(reserved(&f).await, [ACTIVE as i32, STALE as i32]);
    f.pve.assert_finished();
}

#[tokio::test]
async fn a_stale_vmid_without_a_container_is_released() {
    let Some((f, _, mut r)) = built([
        Call::TaskOn("node-2", "vzdestroy", Some("OK")),
        Call::Occupancy(STALE, VmidOccupancy::Free),
        Call::FindVmid(STALE, None),
    ])
    .await
    else {
        return;
    };
    seed_stale(&f).await;
    f.host("node-2").await;
    r.status.stale_task = Some(crate::stale::StaleTask {
        vmid: STALE as i32,
        upid: destroy_upid("node-2", STALE).to_string(),
    });
    assert_eq!(clean(&f, &mut r.status).await, Ok(()));
    assert_eq!(stored_pair(&f).await, (None, None));
    assert_eq!(reserved(&f).await, [ACTIVE as i32]);
    f.pve.assert_finished();
}

#[tokio::test]
async fn delete_waits_while_the_stale_host_is_unhealthy() {
    let Some((f, _, mut r)) = built([
        Call::FindVmid(STALE, Some("node-2")),
        Call::FindVmidError(STALE, 595),
    ])
    .await
    else {
        return;
    };
    seed_stale(&f).await;
    let old_host = f.host("node-2").await;
    f.put_in_maintenance(old_host).await;
    for _ in 0..2 {
        assert_eq!(
            GatewayProvider.delete(&f.ctx(), &mut r).await,
            old_host_unreachable()
        );
    }
    assert_eq!(stored_pair(&f).await.0, Some(STALE as i32));
    assert_eq!(reserved(&f).await, [ACTIVE as i32, STALE as i32]);
    f.pve.assert_finished();
}

#[tokio::test]
async fn running_cleanup_twice_releases_once() {
    let Some((f, _, mut r)) = built([
        Call::FindVmid(STALE, Some("node-2")),
        Call::State("stopped", None),
        Call::DestroyVmidOn(STALE, "node-2"),
        Call::TaskOn("node-2", "vzdestroy", None),
        Call::TaskOn("node-2", "vzdestroy", Some("OK")),
        Call::Occupancy(STALE, VmidOccupancy::Free),
        Call::FindVmid(STALE, None),
    ])
    .await
    else {
        return;
    };
    seed_stale(&f).await;
    f.host("node-2").await;
    assert_eq!(clean(&f, &mut r.status).await, Ok(()));
    assert_eq!(reserved(&f).await, [ACTIVE as i32, STALE as i32]);
    assert_eq!(clean(&f, &mut r.status).await, Ok(()));
    assert_eq!(reserved(&f).await, [ACTIVE as i32]);
    sqlx::query("insert into vmids (vmid, purpose) values ($1, 'vm')")
        .bind(STALE as i32)
        .execute(&f.pool)
        .await
        .unwrap();
    assert_eq!(clean(&f, &mut r.status).await, Ok(()));
    assert_eq!(reserved(&f).await, [ACTIVE as i32, STALE as i32]);
    f.pve.assert_finished();
}

#[tokio::test]
async fn an_unavailable_stale_task_does_not_block_replacement_reconcile() {
    let Some((f, _, mut r)) = built([
        Call::FindVmid(STALE, Some("node-2")),
        Call::State("stopped", None),
        Call::DestroyVmidOn(STALE, "node-2"),
        Call::TaskOn("node-2", "vzdestroy", None),
        Call::FindVmid(ACTIVE, Some("node-1")),
        Call::State("running", None),
        Call::SetNets(false),
        Call::FindVmid(ACTIVE, Some("node-1")),
        // The old host is unavailable while the replacement is rebuilt.
        Call::FindVmid(ACTIVE, None),
        Call::Create("node-1"),
        Call::Task("vzcreate", Some("OK")),
        Call::Find(Some("node-1")),
        Call::State("running", None),
        Call::Find(Some("node-1")),
        // The host recovered; the saved stale task can finish.
        Call::TaskOn("node-2", "vzdestroy", Some("OK")),
        Call::Occupancy(STALE, VmidOccupancy::Free),
        Call::FindVmid(STALE, None),
        Call::FindVmid(ACTIVE, Some("node-1")),
        Call::State("running", None),
        Call::SetNets(false),
        Call::FindVmid(ACTIVE, Some("node-1")),
    ])
    .await
    else {
        return;
    };
    seed_stale(&f).await;
    let old_host = f.host("node-2").await;

    assert_eq!(f.reconcile(&mut r).await, watching());
    assert_eq!(r.status.task, None);
    sqlx::query("update resources set status = $2 where id = $1")
        .bind(f.id)
        .bind(Json(&r.status))
        .execute(&f.pool)
        .await
        .unwrap();
    r.status = f.status().await;
    let checkpoint = r
        .status
        .removals
        .get(&STALE)
        .cloned()
        .expect("checkpointed stale task");
    sqlx::query("update hosts set agent_seen_at = null where id = $1")
        .bind(old_host)
        .execute(&f.pool)
        .await
        .unwrap();

    assert_eq!(f.reconcile(&mut r).await, watching());
    assert_eq!(f.pve.created().last().unwrap().vmid, ACTIVE);
    assert_eq!(r.status.removals.get(&STALE), Some(&checkpoint));
    assert_eq!(reserved(&f).await, [ACTIVE as i32, STALE as i32]);

    sqlx::query("update hosts set agent_seen_at = now() where id = $1")
        .bind(old_host)
        .execute(&f.pool)
        .await
        .unwrap();
    assert_eq!(f.reconcile(&mut r).await, watching());
    assert!(r.status.removals.is_empty());
    assert_eq!(stored_pair(&f).await, (None, None));
    assert_eq!(reserved(&f).await, [ACTIVE as i32]);
    f.pve.assert_finished();
}

#[tokio::test]
async fn delete_reads_the_new_active_id_after_an_in_flight_move_commits() {
    let (old_vmid, new_vmid) = (ACTIVE, STALE);
    let Some((f, _, mut r)) = built([
        Call::FindVmid(old_vmid, Some("node-1")),
        Call::State("stopped", None),
        Call::DestroyVmid(old_vmid),
        Call::Task("vzdestroy", Some("OK")),
        Call::Occupancy(old_vmid, VmidOccupancy::Free),
        Call::FindVmid(old_vmid, None),
        Call::FindVmid(new_vmid, Some("node-2")),
        Call::State("stopped", None),
        Call::DestroyVmid(new_vmid),
        Call::Task("vzdestroy", None),
        Call::Task("vzdestroy", Some("OK")),
        Call::Occupancy(new_vmid, VmidOccupancy::Free),
        Call::FindVmid(new_vmid, None),
    ])
    .await
    else {
        return;
    };
    let new_host = f.host("node-2").await;
    let mut moving = f.pool.begin().await.unwrap();
    let mover: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *moving)
        .await
        .unwrap();
    sqlx::query("insert into vmids (vmid, purpose) values ($1, 'gateway')")
        .bind(new_vmid as i32)
        .execute(&mut *moving)
        .await
        .unwrap();
    sqlx::query(
        "update vpc_gateways set stale_ct_vmid = ct_vmid, stale_node = 'node-1',
                ct_vmid = $2, host_id = $3 where id = $1",
    )
    .bind(f.id)
    .bind(new_vmid as i32)
    .bind(new_host)
    .execute(&mut *moving)
    .await
    .unwrap();

    let ctx = f.ctx();
    let deleting = tokio::spawn(async move {
        let outcome = GatewayProvider.delete(&ctx, &mut r).await;
        (outcome, r)
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let is_waiting: bool = sqlx::query_scalar(
                "select exists (select 1 from pg_stat_activity
                 where datname = current_database() and $1 = any(pg_blocking_pids(pid)))",
            )
            .bind(mover)
            .fetch_one(&f.pool)
            .await
            .unwrap();
            if is_waiting {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("delete waits for the in-flight placement");
    let marked: bool =
        sqlx::query_scalar("select deleting_at is not null from resources where id = $1")
            .bind(f.id)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert!(marked);
    moving.commit().await.unwrap();

    let (outcome, mut r) = deleting.await.unwrap();
    assert!(matches!(outcome, Outcome::Wait(..)));
    assert_eq!(stored_pair(&f).await, (None, None));
    assert_eq!(reserved(&f).await, [new_vmid as i32]);
    assert_eq!(
        f.placement().await,
        Some((Some(new_vmid as i32), Some(new_host)))
    );
    assert_eq!(
        GatewayProvider.delete(&f.ctx(), &mut r).await,
        Outcome::Done
    );
    assert_eq!(stored_pair(&f).await, (None, None));
    assert!(reserved(&f).await.is_empty());
    f.pve.assert_finished();
}

#[tokio::test]
async fn a_move_keeps_an_unresolved_create_reserved_when_the_container_is_absent() {
    let (old_vmid, new_vmid) = (ACTIVE, STALE);
    let Some(f) = Fixture::new([
        Call::Ensure("node-1", false),
        Call::FindVmid(old_vmid, None),
        Call::Create("node-1"),
        Call::Task("vzcreate", None),
        Call::Ensure("node-2", false),
        Call::FindVmid(new_vmid, None),
        Call::Create("node-2"),
        Call::Task("vzcreate", Some("OK")),
        Call::Find(Some("node-2")),
        Call::State("running", None),
        Call::Find(Some("node-2")),
        // The move committed, but the previously persisted status is old.
        Call::Ensure("node-2", false),
        Call::FindVmid(new_vmid, Some("node-2")),
        Call::State("running", None),
        Call::SetNets(false),
        Call::FindVmid(new_vmid, Some("node-2")),
        // A task without a log remains inconclusive even after the host recovers.
        Call::TaskError("vzcreate", 400, r#"{"upid":"no such task"}"#),
        Call::FindVmid(old_vmid, None),
        Call::FindVmid(new_vmid, Some("node-2")),
        Call::State("running", None),
        Call::SetNets(false),
        Call::FindVmid(new_vmid, Some("node-2")),
        Call::TaskError("vzcreate", 400, r#"{"upid":"no such task"}"#),
        Call::FindVmid(old_vmid, None),
        Call::FindVmid(new_vmid, Some("node-2")),
        Call::State("running", None),
        Call::SetNets(false),
        Call::FindVmid(new_vmid, Some("node-2")),
        Call::Task("vzcreate", Some("OK")),
        Call::FindVmid(old_vmid, Some("node-1")),
        Call::State("stopped", None),
        Call::DestroyVmid(old_vmid),
        Call::Task("vzdestroy", Some("OK")),
        Call::Occupancy(old_vmid, VmidOccupancy::Free),
        Call::FindVmid(old_vmid, None),
        Call::FindVmid(new_vmid, Some("node-2")),
        Call::State("running", None),
        Call::SetNets(false),
        Call::FindVmid(new_vmid, Some("node-2")),
    ])
    .await
    else {
        return;
    };
    let old_host = f.host_with_storage("node-1").await;
    f.subnet("10.10.40.0/24", "vneta", false).await;
    let mut r = f.resource().await;
    let creating = Outcome::Wait("gateway container create".into(), Duration::from_secs(5));
    assert_eq!(f.reconcile(&mut r).await, creating);
    let previous_status = r.status.clone();
    f.host_with_storage("node-2").await;
    f.put_in_maintenance(old_host).await;

    assert_eq!(f.reconcile(&mut r).await, watching());
    assert_eq!(r.status.task, None);
    assert!(r.status.stale_task.is_some());
    assert_eq!(reserved(&f).await, [old_vmid as i32, new_vmid as i32]);
    r.status = previous_status;
    assert_eq!(f.reconcile(&mut r).await, watching());
    assert!(r.status.stale_task.is_some());

    sqlx::query("update hosts set maintenance = false")
        .execute(&f.pool)
        .await
        .unwrap();
    let checkpoint = r.status.stale_task.clone();
    for _ in 0..2 {
        assert_eq!(f.reconcile(&mut r).await, watching());
        assert_eq!(r.status.stale_task, checkpoint);
        assert_eq!(reserved(&f).await, [old_vmid as i32, new_vmid as i32]);
    }
    assert_eq!(f.reconcile(&mut r).await, watching());
    assert_eq!(stored_pair(&f).await, (None, None));
    assert_eq!(reserved(&f).await, [new_vmid as i32]);
    f.pve.assert_finished();
}

#[tokio::test]
async fn a_failed_outgoing_start_still_allows_stale_removal() {
    let Some(f) = Fixture::new([
        Call::Ensure("node-1", false),
        Call::FindVmid(ACTIVE, None),
        Call::Create("node-1"),
        Call::Task("vzcreate", Some("OK")),
        Call::Find(Some("node-1")),
        Call::State("stopped", None),
        Call::Find(Some("node-1")),
        Call::Start(true),
        Call::Task("vzstart", None),
        Call::Ensure("node-2", false),
        Call::FindVmid(STALE, None),
        Call::Create("node-2"),
        Call::Task("vzcreate", Some("OK")),
        Call::Find(Some("node-2")),
        Call::State("running", None),
        Call::Find(Some("node-2")),
        Call::Task("vzstart", Some("start failed")),
        Call::FindVmid(ACTIVE, Some("node-1")),
        Call::State("stopped", None),
        Call::DestroyVmid(ACTIVE),
        Call::Task("vzdestroy", Some("OK")),
        Call::Occupancy(ACTIVE, VmidOccupancy::Free),
        Call::FindVmid(ACTIVE, None),
        Call::FindVmid(STALE, Some("node-2")),
        Call::State("running", None),
        Call::SetNets(false),
        Call::FindVmid(STALE, Some("node-2")),
    ])
    .await
    else {
        return;
    };
    let old_host = f.host_with_storage("node-1").await;
    f.subnet("10.10.40.0/24", "vneta", false).await;
    let mut r = f.resource().await;
    assert_eq!(
        f.reconcile(&mut r).await,
        Outcome::Wait("gateway container start".into(), Duration::from_secs(5))
    );
    let new_host = f.host_with_storage("node-2").await;
    f.put_in_maintenance(old_host).await;
    assert_eq!(f.reconcile(&mut r).await, watching());
    assert!(r.status.stale_task.is_some());
    assert_eq!(stored_pair(&f).await.0, Some(ACTIVE as i32));

    sqlx::query("update hosts set maintenance = false where id = $1")
        .bind(old_host)
        .execute(&f.pool)
        .await
        .unwrap();
    assert_eq!(f.reconcile(&mut r).await, watching());
    assert_eq!(
        f.placement().await,
        Some((Some(STALE as i32), Some(new_host)))
    );
    assert_eq!(r.status.stale_task, None);
    assert_eq!(stored_pair(&f).await, (None, None));
    assert_eq!(reserved(&f).await, [STALE as i32]);
    f.pve.assert_finished();
}

#[tokio::test]
async fn a_move_quarantines_a_create_without_a_durable_upid() {
    let Some(f) = Fixture::new([
        Call::Ensure("node-1", false),
        Call::FindVmid(ACTIVE, None),
        Call::CreateResponseLost,
        Call::Ensure("node-2", false),
        Call::FindVmid(ACTIVE, None),
        Call::FindVmid(STALE, None),
        Call::Create("node-2"),
        Call::Task("vzcreate", Some("OK")),
        Call::Find(Some("node-2")),
        Call::State("running", None),
        Call::Find(Some("node-2")),
        Call::FindVmid(ACTIVE, None),
        Call::FindVmid(ACTIVE, Some("node-1")),
        Call::State("stopped", None),
        Call::DestroyVmid(ACTIVE),
        Call::Task("vzdestroy", Some("OK")),
        Call::Occupancy(ACTIVE, VmidOccupancy::Free),
        Call::FindVmid(ACTIVE, None),
        Call::FindVmid(STALE, Some("node-2")),
        Call::State("stopped", None),
        Call::DestroyVmidOn(STALE, "node-2"),
        Call::TaskOn("node-2", "vzdestroy", Some("OK")),
        Call::Occupancy(STALE, VmidOccupancy::Free),
        Call::FindVmid(STALE, None),
    ])
    .await
    else {
        return;
    };
    let old_host = f.host_with_storage("node-1").await;
    f.subnet("10.10.40.0/24", "vneta", false).await;
    let mut r = f.resource().await;
    assert!(matches!(f.reconcile(&mut r).await, Outcome::Wait(..)));

    // Simulate losing the in-memory status before the engine checkpoints it.
    let mut r = f.resource().await;
    assert_eq!(r.status.task, None);
    assert_eq!(r.status.ct_vmid, None);
    f.host_with_storage("node-2").await;
    f.put_in_maintenance(old_host).await;
    assert_eq!(f.reconcile(&mut r).await, watching());
    assert_eq!(r.status.ct_vmid, Some(STALE));
    assert_eq!(r.status.stale_task, None);
    assert_eq!(reserved(&f).await, [ACTIVE as i32, STALE as i32]);

    sqlx::query("update hosts set maintenance = false where id = $1")
        .bind(old_host)
        .execute(&f.pool)
        .await
        .unwrap();
    assert_eq!(
        GatewayProvider.delete(&f.ctx(), &mut r).await,
        crate::creation::unresolved_create()
    );
    assert_eq!(reserved(&f).await, [ACTIVE as i32, STALE as i32]);

    // The old create eventually becomes visible, unlocked and removable.
    assert_eq!(
        GatewayProvider.delete(&f.ctx(), &mut r).await,
        Outcome::Done
    );
    assert_eq!(stored_pair(&f).await, (None, None));
    assert!(reserved(&f).await.is_empty());
    f.pve.assert_finished();
}

#[tokio::test]
async fn a_move_quarantines_an_absent_vmid_from_before_create_tracking() {
    let Some((f, old_host, mut r)) = built([
        Call::Ensure("node-2", false),
        Call::FindVmid(ACTIVE, None),
        Call::FindVmid(STALE, None),
        Call::Create("node-2"),
        Call::Task("vzcreate", Some("OK")),
        Call::Find(Some("node-2")),
        Call::State("running", None),
        Call::Find(Some("node-2")),
    ])
    .await
    else {
        return;
    };
    // The older status cannot establish whether a rebuild request was lost.
    r.status.pending_create_vmids = None;
    sqlx::query("update resources set status = $2 where id = $1")
        .bind(f.id)
        .bind(Json(&r.status))
        .execute(&f.pool)
        .await
        .unwrap();
    r.status = f.status().await;

    f.host_with_storage("node-2").await;
    f.put_in_maintenance(old_host).await;
    assert_eq!(f.reconcile(&mut r).await, watching());
    assert_eq!(r.status.ct_vmid, Some(STALE));
    assert_eq!(stored_pair(&f).await.0, Some(ACTIVE as i32));
    assert_eq!(reserved(&f).await, [ACTIVE as i32, STALE as i32]);
    f.pve.assert_finished();
}

#[tokio::test]
async fn stale_cleanup_uses_the_actual_holder_after_a_fallback_move() {
    let (a, b) = (ACTIVE, STALE);
    let Some((f, host1, mut r)) = built([
        Call::Ensure("node-2", false),
        Call::FindVmid(a, Some("node-1")),
        Call::FindVmid(b, None),
        Call::Create("node-2"),
        Call::Task("vzcreate", Some("OK")),
        Call::Find(Some("node-2")),
        Call::State("running", None),
        Call::Find(Some("node-2")),
        // Fallback placement reuses b, which is still on the unavailable node-2.
        Call::Ensure("node-1", false),
        Call::FindVmid(a, Some("node-1")),
        Call::State("stopped", None),
        Call::DestroyVmid(a),
        Call::Task("vzdestroy", Some("OK")),
        Call::Occupancy(a, VmidOccupancy::Free),
        Call::FindVmid(a, None),
        Call::FindVmid(b, Some("node-2")),
        // The next move records desired node-1, but b is still on node-2.
        Call::Ensure("node-2", false),
        Call::FindVmid(b, Some("node-2")),
        Call::State("stopped", None),
        Call::DestroyVmidOn(b, "node-2"),
        Call::TaskOn("node-2", "vzdestroy", Some("OK")),
        Call::Occupancy(b, VmidOccupancy::Free),
        Call::FindVmid(b, None),
        Call::FindVmid(a, None),
        Call::Create("node-2"),
        Call::Task("vzcreate", Some("OK")),
        Call::Find(Some("node-2")),
        Call::State("running", None),
        Call::Find(Some("node-2")),
    ])
    .await
    else {
        return;
    };
    let host2 = f.host_with_storage("node-2").await;
    f.put_in_maintenance(host1).await;
    assert_eq!(f.reconcile(&mut r).await, watching());
    assert_eq!(
        stored_pair(&f).await,
        (Some(a as i32), Some("node-1".into()))
    );
    f.put_in_maintenance(host2).await;
    assert_eq!(f.reconcile(&mut r).await, old_host_unreachable());
    assert_eq!(f.placement().await, Some((Some(b as i32), Some(host1))));
    assert_eq!(stored_pair(&f).await, (None, None));
    f.put_in_maintenance(host1).await;

    assert_eq!(f.reconcile(&mut r).await, watching());
    assert_eq!(f.placement().await, Some((Some(a as i32), Some(host2))));
    assert_eq!(stored_pair(&f).await, (None, None));
    assert_eq!(reserved(&f).await, [a as i32]);
    f.pve.assert_finished();
}
