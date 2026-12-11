//! Regression tests for placement races.

use super::*;

#[tokio::test]
async fn placement_counts_a_volume_reservation_committed_while_waiting() {
    let Some((_test, db)) = bump_db().await else {
        return;
    };
    let pool = db.pool();
    let (id, _, host_id) = seed_unplaced_vm(pool).await;
    let vm = row::load(pool, id).await.unwrap().unwrap();
    let placement = choose_placement(pool, &vm).await;
    let mut volume = pool.begin().await.unwrap();
    hosts::lock_candidate(&mut volume, host_id, DEFAULT_VM_MEMORY_OVERHEAD_MIB)
        .await
        .unwrap();
    let volume_id: Uuid = sqlx::query_scalar(
        "insert into resources (project_id, kind, name) \
         select project_id, 'volume', 'disk' from resources where id = $1 returning id",
    )
    .bind(id)
    .fetch_one(&mut *volume)
    .await
    .unwrap();
    sqlx::query(
        "insert into volumes (id, size_gib, storage_class_id, storage_id, serial) \
                 values ($1, 800, $2, $3, 'disk')",
    )
    .bind(volume_id)
    .bind(vm.spec.boot_storage_class_id)
    .bind(placement.storage_id)
    .execute(&mut *volume)
    .await
    .unwrap();
    let (result, ()) = tokio::join!(record_placement(pool, id, &placement), async {
        wait_for_lock_waiters(pool, 1, None).await;
        volume.commit().await.unwrap();
    });
    assert_eq!(
        result,
        row::Placed::HostNoLongerFits(PlacementError::NoCapacity(vec![(
            host_id,
            Reason::StorageFull { refuse_percent: 80 },
        )]))
    );
    let candidates = hosts::candidates(pool, DEFAULT_VM_MEMORY_OVERHEAD_MIB)
        .await
        .unwrap();
    assert_eq!(candidates[0].storages[0].used_bytes, Some(800 * GIB));
    sqlx::query(
        "update resources set status = jsonb_build_object('disk_created_at', \
                 (now() - interval '1 minute')::text) where id = $1",
    )
    .bind(volume_id)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("update host_storages set observed_at = now() where id = $1")
        .bind(placement.storage_id)
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(
        record_placement(pool, id, &placement).await,
        row::Placed::Recorded
    );
}

#[tokio::test]
async fn placement_reloads_a_size_edit_committed_while_waiting_for_the_vm_lock() {
    let Some((_test, db)) = bump_db().await else {
        return;
    };
    let pool = db.pool();
    let (id, _, host_id) = seed_unplaced_vm(pool).await;
    let mut vm = row::load(pool, id).await.unwrap().unwrap();
    let (fallback, storage) = seed_fallback(pool, vm.spec.boot_storage_class_id).await;
    assert_eq!(choose_placement(pool, &vm).await.host_id, host_id);

    let mut edit = pool.begin().await.unwrap();
    sqlx::query(
        "update virtual_machines set vcpu = 20, memory_mib = 8192, boot_disk_gib = 40 \
         where id = $1",
    )
    .bind(id)
    .execute(&mut *edit)
    .await
    .unwrap();
    let ctx = bump_ctx(pool);
    let mut r = vm_resource(id, &vm);
    let (outcome, ()) = tokio::join!(
        VmProvider.step_place(&ctx, &mut r, &mut vm, OffsetDateTime::now_utc()),
        async {
            wait_for_lock_waiters(pool, 1, None).await;
            edit.commit().await.unwrap();
        },
    );
    outcome.unwrap();
    assert_eq!(r.status.host_id, Some(fallback));
    assert_eq!(r.status.boot_storage_id, Some(storage));
    assert_eq!(
        (r.spec.vcpu, r.spec.memory_mib, r.spec.boot_disk_gib),
        (20, 8192, 40)
    );
    let persisted = row::load(pool, id).await.unwrap().unwrap();
    assert_eq!(persisted.status.host_id, Some(fallback));
    assert_eq!(persisted.status.boot_storage_id, Some(storage));
    assert_eq!(persisted.spec, r.spec);
}

#[tokio::test]
async fn placement_rechecks_storage_updated_while_waiting_for_the_vm_lock() {
    let Some((_test, db)) = bump_db().await else {
        return;
    };
    let pool = db.pool();
    let (id, _, host_id) = seed_unplaced_vm(pool).await;
    let vm = row::load(pool, id).await.unwrap().unwrap();
    let placement = choose_placement(pool, &vm).await;
    assert_eq!(placement.host_id, host_id);

    let mut blocker = pool.begin().await.unwrap();
    let blocker_pid = sqlx::query_scalar(
        "select pg_backend_pid() from virtual_machines where id = $1 for no key update",
    )
    .bind(id)
    .fetch_one(&mut *blocker)
    .await
    .unwrap();
    let (result, ()) = tokio::join!(record_placement(pool, id, &placement), async {
        wait_for_lock_waiters(pool, 1, Some(blocker_pid)).await;
        let inventory = hosts::StorageInventory {
            pve_storage: "local-lvm".to_owned(),
            total_bytes: 1024 * GIB,
            used_bytes: 820 * GIB,
        };
        let storage = tokio::time::timeout(
            Duration::from_secs(5),
            hosts::upsert_storage(pool, host_id, &inventory, OffsetDateTime::now_utc()),
        )
        .await
        .expect("inventory update completed while the VM was locked")
        .unwrap();
        assert_eq!(storage, placement.storage_id);
        blocker.commit().await.unwrap();
    },);
    assert_eq!(
        result,
        row::Placed::HostNoLongerFits(PlacementError::NoCapacity(vec![(
            host_id,
            Reason::StorageFull { refuse_percent: 80 },
        )]))
    );
    assert_eq!(
        row::load(pool, id).await.unwrap().unwrap().status,
        vm.status
    );
}

#[tokio::test]
async fn placement_reports_the_second_locked_rejection_without_a_third_attempt() {
    let Some((_test, db)) = bump_db().await else {
        return;
    };
    let pool = db.pool();
    let (id, _, host_id) = seed_unplaced_vm(pool).await;
    let mut vm = row::load(pool, id).await.unwrap().unwrap();
    let (fallback, _) = seed_fallback(pool, vm.spec.boot_storage_class_id).await;
    assert_eq!(choose_placement(pool, &vm).await.host_id, host_id);

    let mut first = pool.begin().await.unwrap();
    hosts::set_maintenance(&mut *first, host_id, true)
        .await
        .unwrap();
    let mut second = pool.begin().await.unwrap();
    hosts::set_memory_limit_mib(&mut *second, fallback, Some(1024))
        .await
        .unwrap();
    let second_pid = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *second)
        .await
        .unwrap();
    let ctx = bump_ctx(pool);
    let mut r = vm_resource(id, &vm);
    let (outcome, ()) = tokio::join!(
        VmProvider.step_place(&ctx, &mut r, &mut vm, OffsetDateTime::now_utc()),
        async {
            wait_for_lock_waiters(pool, 1, None).await;
            first.commit().await.unwrap();
            wait_for_lock_waiters(pool, 1, Some(second_pid)).await;
            // A third try would now succeed on the first host.
            hosts::set_maintenance(pool, host_id, false).await.unwrap();
            second.commit().await.unwrap();
        },
    );

    let error = outcome.unwrap_err();
    assert!(
        matches!(
            &error,
            Error::Placement(PlacementError::NoCapacity(reasons))
                if reasons.as_slice() == [(fallback, Reason::Memory {
                    requested_mib: 4096,
                    free_mib: 1024,
                })]
        ),
        "{error:?}"
    );
    assert_eq!(
        user_message(&error).1.as_deref(),
        Some("not enough memory: 1024 MiB free, 4096 MiB wanted")
    );
    assert_eq!(
        row::load(pool, id).await.unwrap().unwrap().status.host_id,
        None
    );
}
