//! Capacity tests for placement: gateway memory, per-VM memory overhead and
//! one core per gateway (`gateways::pick_host`, `hosts::candidates`).

use super::tests::{
    db, healthy_host, pick_host_in_tx, pick_while_host_locked, subnet_with_gateway,
};
use super::*;
use crate::hosts::{candidates, set_memory_limit_mib};
use sqlx::PgPool;

async fn another_gateway(pool: &PgPool, host: Option<Uuid>, memory_mib: Option<i32>) {
    sqlx::query(
        "WITH project AS (
             INSERT INTO projects (name) VALUES ('another') RETURNING id
         ), vpc_resource AS (
             INSERT INTO resources (project_id, kind, name)
             SELECT id, 'vpc', 'another' FROM project RETURNING id, project_id
         ), vpc AS (
             INSERT INTO vpcs (id, vrf_vni, sdn_zone)
             SELECT id, 6002, 'another' FROM vpc_resource
         ), gateway_resource AS (
             INSERT INTO resources (project_id, kind, name, parent_id)
             SELECT project_id, 'gateway', 'gateway', id FROM vpc_resource
             RETURNING id, parent_id
         )
         INSERT INTO vpc_gateways (id, vpc_id, host_id, memory_mib)
         SELECT id, parent_id, $1, $2 FROM gateway_resource",
    )
    .bind(host)
    .bind(memory_mib)
    .execute(pool)
    .await
    .expect("insert another gateway");
}

async fn vm_on_host(db: impl PgExecutor<'_>, host: Uuid, subnet: Uuid) {
    sqlx::query(
        "WITH vm_resource AS (
             INSERT INTO resources (project_id, kind, name)
             SELECT project_id, 'vm', 'test-vm' FROM resources WHERE id = $2
             RETURNING id
         ), release AS (
             INSERT INTO image_releases (distro, release, display_name)
             VALUES ('ubuntu', '24.04', 'Ubuntu') RETURNING id
         ), build AS (
             INSERT INTO image_builds (release_id, serial, reason)
             SELECT id, '1', 'new_release' FROM release RETURNING id
         ), class AS (
             INSERT INTO storage_classes (name) VALUES ('capacity-test') RETURNING id
         ), vmid AS (
             INSERT INTO vmids (vmid, purpose) VALUES (10000, 'vm') RETURNING vmid
         )
         INSERT INTO virtual_machines (id, vmid, subnet_id, host_id, image_build_id,
             vcpu, memory_mib, boot_disk_gib, boot_storage_class_id, mac_address, login_user)
         SELECT vm_resource.id, vmid.vmid, $2, $1, build.id,
                2, 1024, 10, class.id, 'aa:bb:cc:dd:ee:ff', 'ubuntu'
         FROM vm_resource, vmid, build, class",
    )
    .bind(host)
    .bind(subnet)
    .execute(db)
    .await
    .expect("insert VM");
}

#[tokio::test]
async fn pick_host_rechecks_memory_after_concurrent_vm_placement() {
    let Some((_test, db)) = db().await else {
        return;
    };
    let pool = db.pool();
    let host = healthy_host(pool, "a", "node-1").await;
    let subnet = subnet_with_gateway(pool, host).await;
    set_memory_limit_mib(pool, host, Some(1024)).await.unwrap();
    assert_eq!(
        pick_host_in_tx(pool, 128, 0).await.unwrap().unwrap().0,
        host
    );

    let mut vm_placement = pool.begin().await.unwrap();
    crate::hosts::lock_candidate(&mut vm_placement, host, 0)
        .await
        .unwrap()
        .expect("host is available for VM placement");
    vm_on_host(&mut *vm_placement, host, subnet).await;

    assert_eq!(pick_while_host_locked(pool, vm_placement).await, None);
}

/// A second Virtual Machine of 1024 MiB and 2 vCPUs on the host, reusing the
/// image build [`vm_on_host`] created.
async fn another_vm(pool: &PgPool, host: Uuid, subnet: Uuid, vmid: i32) {
    sqlx::query(
        "WITH vm_resource AS (
             INSERT INTO resources (project_id, kind, name)
             SELECT project_id, 'vm', 'test-vm-2' FROM resources WHERE id = $2
             RETURNING id
         ), class AS (
             INSERT INTO storage_classes (name) VALUES ('capacity-test-2') RETURNING id
         ), build AS (
             SELECT id FROM image_builds LIMIT 1
         ), vmid_row AS (
             INSERT INTO vmids (vmid, purpose) VALUES ($3, 'vm') RETURNING vmid
         )
         INSERT INTO virtual_machines (id, vmid, subnet_id, host_id, image_build_id,
             vcpu, memory_mib, boot_disk_gib, boot_storage_class_id, mac_address, login_user)
         SELECT vm_resource.id, vmid_row.vmid, $2, $1, build.id,
                2, 1024, 10, class.id, 'aa:bb:cc:dd:ee:02', 'ubuntu'
         FROM vm_resource, vmid_row, build, class",
    )
    .bind(host)
    .bind(subnet)
    .bind(vmid)
    .execute(pool)
    .await
    .expect("insert another VM");
}

#[tokio::test]
async fn candidates_count_gateway_memory_and_one_core_each() {
    let Some((_test, db)) = db().await else {
        return;
    };
    let pool = db.pool();
    let host = healthy_host(pool, "a", "node-1").await;
    let subnet = subnet_with_gateway(pool, host).await;
    sqlx::query("UPDATE vpc_gateways SET memory_mib = 128")
        .execute(pool)
        .await
        .expect("size gateway");
    another_gateway(pool, Some(host), Some(128)).await;
    vm_on_host(pool, host, subnet).await;

    let candidate = candidates(pool, 0)
        .await
        .expect("placement candidates")
        .remove(0);
    // The Virtual Machine's 2 vCPUs plus one core per gateway (CAP-11).
    assert_eq!(candidate.used_vcpu, 2 + 2 * GATEWAY_VCPU);
    assert_eq!(candidate.used_memory_mib, 1280);
}

#[tokio::test]
async fn candidates_ignore_unplaced_or_unsized_gateways() {
    let Some((_test, db)) = db().await else {
        return;
    };
    let pool = db.pool();
    let host = healthy_host(pool, "a", "node-1").await;
    subnet_with_gateway(pool, host).await;
    another_gateway(pool, None, Some(128)).await;

    let candidate = candidates(pool, 0)
        .await
        .expect("placement candidates")
        .remove(0);
    assert_eq!(candidate.used_memory_mib, 0);
}

#[tokio::test]
async fn candidates_add_the_overhead_per_vm() {
    let Some((_test, db)) = db().await else {
        return;
    };
    let pool = db.pool();
    let host = healthy_host(pool, "a", "node-1").await;
    let subnet = subnet_with_gateway(pool, host).await;
    vm_on_host(pool, host, subnet).await;
    another_vm(pool, host, subnet, 10001).await;

    // 2 × 1024 MiB of Virtual Machines plus 2 × 64 MiB of overhead; the
    // gateway is unsized (NULL memory_mib), so it adds no memory.
    let candidate = candidates(pool, 64)
        .await
        .expect("placement candidates")
        .remove(0);
    assert_eq!(candidate.used_memory_mib, 2176);
}

#[tokio::test]
async fn candidates_count_a_core_per_gateway() {
    let Some((_test, db)) = db().await else {
        return;
    };
    let pool = db.pool();
    let host = healthy_host(pool, "a", "node-1").await;
    let subnet = subnet_with_gateway(pool, host).await;
    vm_on_host(pool, host, subnet).await;
    another_gateway(pool, Some(host), None).await;

    // 2 vCPUs of the Virtual Machine plus one core per gateway (CAP-11).
    let candidate = candidates(pool, 0)
        .await
        .expect("placement candidates")
        .remove(0);
    assert_eq!(candidate.used_vcpu, 2 + 2 * GATEWAY_VCPU);
}

#[tokio::test]
async fn pick_host_skips_a_host_without_room_for_a_gateway() {
    let Some((_test, db)) = db().await else {
        return;
    };
    let pool = db.pool();
    let first = healthy_host(pool, "a", "node-1").await;
    let second = healthy_host(pool, "b", "node-2").await;
    let subnet = subnet_with_gateway(pool, first).await;
    vm_on_host(pool, first, subnet).await;
    sqlx::query("UPDATE vpc_gateways SET memory_mib = 128")
        .execute(pool)
        .await
        .expect("size first gateway");
    another_gateway(pool, Some(second), Some(128)).await;
    sqlx::query(
        "UPDATE hosts SET memory_limit_mib = CASE
            WHEN id = $1 THEN 1024 + 128 + 64 ELSE 128 + 128 END",
    )
    .bind(first)
    .execute(pool)
    .await
    .expect("set host capacity");

    assert_eq!(
        pick_host_in_tx(pool, 64, 0).await.unwrap().unwrap().0,
        first
    );
    assert_eq!(
        pick_host_in_tx(pool, 128, 0).await.unwrap().unwrap().0,
        second
    );
    assert_eq!(pick_host_in_tx(pool, 129, 0).await.unwrap(), None);
}

#[tokio::test]
async fn pick_host_counts_the_vm_overhead() {
    let Some((_test, db)) = db().await else {
        return;
    };
    let pool = db.pool();
    let host = healthy_host(pool, "a", "node-1").await;
    let subnet = subnet_with_gateway(pool, host).await;
    vm_on_host(pool, host, subnet).await; // 1024 MiB; the gateway is unsized
    assert!(set_memory_limit_mib(pool, host, Some(2048)).await.unwrap());

    // With the 64 MiB overhead the host has 2048 - 1024 - 64 = 960 free.
    assert!(pick_host_in_tx(pool, 960, 64).await.unwrap().is_some());
    assert_eq!(pick_host_in_tx(pool, 961, 64).await.unwrap(), None);
    // Without the overhead it has 1024 free.
    assert!(pick_host_in_tx(pool, 1024, 0).await.unwrap().is_some());
    assert_eq!(pick_host_in_tx(pool, 1025, 0).await.unwrap(), None);
}

#[tokio::test]
async fn pick_host_respects_the_memory_limit() {
    let Some((_test, db)) = db().await else {
        return;
    };
    let pool = db.pool();
    let host = healthy_host(pool, "a", "node-1").await; // 32 GiB, default limit 28 GiB
    assert!(pick_host_in_tx(pool, 28672, 0).await.unwrap().is_some());
    assert_eq!(pick_host_in_tx(pool, 28673, 0).await.unwrap(), None);
    // The set limit replaces the default; NULL goes back to it.
    assert!(set_memory_limit_mib(pool, host, Some(1024)).await.unwrap());
    assert!(pick_host_in_tx(pool, 1024, 0).await.unwrap().is_some());
    assert_eq!(pick_host_in_tx(pool, 1025, 0).await.unwrap(), None);
    assert!(set_memory_limit_mib(pool, host, None).await.unwrap());
    assert!(pick_host_in_tx(pool, 28672, 0).await.unwrap().is_some());
}
