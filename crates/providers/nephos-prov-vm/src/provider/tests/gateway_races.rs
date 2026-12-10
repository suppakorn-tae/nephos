//! Concurrent address reservation and gateway version updates.

use std::net::Ipv4Addr;

use super::*;
use crate::gateway_bump::allocate_and_bump;
use nephos_store::gateways;

#[tokio::test]
async fn reservation_bumps_a_gateway_inserted_while_it_waits() {
    let Some((_test, db)) = bump_db().await else {
        return;
    };
    let pool = db.pool();
    let (vm, subnet, host) = seed_unplaced_vm(pool).await;

    // Keep the address write blocked while the gateway inserts and publishes.
    let mut vm_lock = pool.begin().await.unwrap();
    sqlx::query("select id from virtual_machines where id = $1 for no key update")
        .bind(vm)
        .execute(&mut *vm_lock)
        .await
        .unwrap();
    let mut gateway = pool.begin().await.unwrap();
    insert_gateway(&mut gateway, subnet, host).await;

    let worker_pool = pool.clone();
    let worker = tokio::spawn(async move { allocate_and_bump(&worker_pool, vm, subnet).await });
    wait_for_lock_waiters(pool, 1, None).await;

    gateways::bump_host_config(&mut *gateway, host)
        .await
        .unwrap();
    gateway.commit().await.unwrap();
    assert_eq!(config_version(pool, host).await, 1);
    assert!(
        row::load(pool, vm)
            .await
            .unwrap()
            .unwrap()
            .status
            .private_ip
            .is_none()
    );
    vm_lock.commit().await.unwrap();

    let ip = tokio::time::timeout(Duration::from_secs(5), worker)
        .await
        .expect("reservation finished")
        .unwrap()
        .unwrap();
    assert_eq!(ip, Ipv4Addr::new(172, 16, 5, 3));
    assert_eq!(config_version(pool, host).await, 2);
    assert_eq!(allocate_and_bump(pool, vm, subnet).await.unwrap(), ip);
    assert_eq!(config_version(pool, host).await, 2);
}

#[tokio::test]
async fn reservation_losing_an_address_race_retries_and_bumps_once() {
    let Some((_test, db)) = bump_db().await else {
        return;
    };
    let pool = db.pool();
    let (vm, subnet, host) = seed_unplaced_vm(pool).await;
    place_gateway(pool, subnet, host).await;
    let spec = row::load(pool, vm).await.unwrap().unwrap().spec;
    let winner_vm = insert_unplaced_vm(
        pool,
        spec.project_id.as_uuid(),
        subnet,
        spec.image_build_id,
        spec.boot_storage_class_id,
        "vm-winner",
        10002,
    )
    .await;

    let mut winner = pool.begin().await.unwrap();
    let winner_pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *winner)
        .await
        .unwrap();
    let first = nephos_ipam::allocate_vm_address_in(&mut winner, winner_vm)
        .await
        .unwrap();
    assert_eq!(first, Ipv4Addr::new(172, 16, 5, 3));

    // The worker picks the uncommitted winner's address and waits at its
    // unique check. Committing the winner makes that attempt fail.
    let worker_pool = pool.clone();
    let worker = tokio::spawn(async move { allocate_and_bump(&worker_pool, vm, subnet).await });
    wait_for_lock_waiters(pool, 1, Some(winner_pid)).await;
    assert_eq!(config_version(pool, host).await, 0);
    winner.commit().await.unwrap();

    let ip = tokio::time::timeout(Duration::from_secs(5), worker)
        .await
        .expect("reservation retried")
        .unwrap()
        .unwrap();
    assert_eq!(ip, Ipv4Addr::new(172, 16, 5, 4));
    assert_eq!(config_version(pool, host).await, 1);
    assert_eq!(allocate_and_bump(pool, vm, subnet).await.unwrap(), ip);
    assert_eq!(config_version(pool, host).await, 1);
}
