//! Gateway placement and stale container cleanup tests.

use std::time::Instant;

use crate::stale::{CleanupMode, clean_stale, old_host_unreachable};

use super::follow::built;
use super::*;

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
        Call::State("running", None),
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
        Call::DestroyVmid(STALE),
        Call::Task("vzdestroy", Some("OK")),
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
    assert!(matches!(
        clean(&f, &mut r.status).await,
        Err(Outcome::Failed(_))
    ));
    assert_eq!(
        stored_pair(&f).await,
        (Some(STALE as i32), Some("node-2".into()))
    );
    assert_eq!(reserved(&f).await, [ACTIVE as i32, STALE as i32]);
    f.pve.assert_finished();
}

#[tokio::test]
async fn a_stale_vmid_without_a_container_is_released() {
    let Some((f, _, mut r)) = built([Call::FindVmid(STALE, None)]).await else {
        return;
    };
    seed_stale(&f).await;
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
        Call::DestroyVmid(STALE),
        Call::TaskError("vzdestroy", 400, r#"{"upid":"no such task"}"#),
        Call::FindVmid(STALE, Some("node-2")),
        Call::FindVmid(STALE, None),
    ])
    .await
    else {
        return;
    };
    seed_stale(&f).await;
    f.host("node-2").await;
    assert!(matches!(
        clean(&f, &mut r.status).await,
        Err(Outcome::Wait(..))
    ));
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
