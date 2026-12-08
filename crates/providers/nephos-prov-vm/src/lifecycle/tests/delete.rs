//! Tests for deleting a VM and its volumes.

use super::*;

// ---- delete ----------------------------------------------------------

#[tokio::test]
async fn delete_releases_vmid_and_address_and_is_idempotent() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let (f, addr) = FakePve::start().await;
    let pve = client_for(addr);
    let vmid = 10001u32;
    let (id, _) = seed_vm(pool).await;
    let ctx = VmCtx::new(pool.clone(), pve.clone());

    pool_member(&f, vmid);
    vm_config(&f, vmid);
    vm_status_running(&f, vmid);
    f.on(
        "POST",
        &format!("/nodes/{NODE}/qemu/{vmid}/status/stop"),
        json!(UPID),
    );
    task_ok(&f);
    f.on("DELETE", &format!("/nodes/{NODE}/qemu/{vmid}"), json!(UPID));
    task_ok(&f);

    // Address held by this VM.
    let held: bool =
        sqlx::query_scalar("select private_ip is not null from virtual_machines where id = $1")
            .bind(id)
            .fetch_one(pool)
            .await
            .expect("read private_ip");
    assert!(held);

    VmProvider.delete_inner(&ctx, id).await.expect("delete");

    // VM gone from Proxmox, row removed, VMID and address released.
    let gone: bool =
        sqlx::query_scalar("select exists(select 1 from virtual_machines where id = $1)")
            .bind(id)
            .fetch_one(pool)
            .await
            .expect("read vm row");
    assert!(!gone, "virtual_machines row removed");
    let vmid_held: (i64,) = sqlx::query_as("select count(*) from vmids where vmid = 10001")
        .fetch_one(pool)
        .await
        .expect("read vmids");
    assert_eq!(vmid_held.0, 0, "VMID released");

    // Idempotent: second delete is a no-op, no new Proxmox mutations.
    let before_mutations = f.mutation_count();
    VmProvider
        .delete_inner(&ctx, id)
        .await
        .expect("delete again");
    assert_eq!(
        f.mutation_count(),
        before_mutations,
        "second delete sends nothing"
    );
}

#[tokio::test]
async fn delete_keeps_data_volumes_unless_delete_with_vm() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let (f, addr) = FakePve::start().await;
    let pve = client_for(addr);
    let vmid = 10001u32;
    let (id, _) = seed_vm(pool).await;
    let ctx = VmCtx::new(pool.clone(), pve.clone());

    let storage_class_id: Uuid = sqlx::query_scalar("select id from storage_classes limit 1")
        .fetch_one(pool)
        .await
        .expect("storage class");

    let project_id: Uuid = sqlx::query_scalar("select project_id from resources limit 1")
        .fetch_one(pool)
        .await
        .expect("project");
    let vol_keep = Uuid::now_v7();
    let vol_drop = Uuid::now_v7();
    sqlx::query(
        "insert into resources (id, project_id, kind, name) values ($1, $2, 'volume', 'vol-keep')",
    )
    .bind(vol_keep)
    .bind(project_id)
    .execute(pool)
    .await
    .expect("vol keep resource");
    sqlx::query(
        "insert into resources (id, project_id, kind, name) values ($1, $2, 'volume', 'vol-drop')",
    )
    .bind(vol_drop)
    .bind(project_id)
    .execute(pool)
    .await
    .expect("vol drop resource");
    sqlx::query("insert into volumes (id, kind, size_gib, storage_class_id, vm_id, scsi_slot, serial, delete_with_vm) values ($1, 'volume', 10, $2, $3, 1, 'sn-keep', false)")
        .bind(vol_keep).bind(storage_class_id).bind(id).execute(pool).await.expect("vol keep");
    sqlx::query("insert into volumes (id, kind, size_gib, storage_class_id, vm_id, scsi_slot, serial, delete_with_vm) values ($1, 'volume', 10, $2, $3, 2, 'sn-drop', true)")
        .bind(vol_drop).bind(storage_class_id).bind(id).execute(pool).await.expect("vol drop");

    pool_member(&f, vmid);
    vm_config(&f, vmid);
    f.on("DELETE", &format!("/nodes/{NODE}/qemu/{vmid}"), json!(UPID));
    task_ok(&f);

    VmProvider.delete_inner(&ctx, id).await.expect("delete");

    // Kept volume survives with vm_id nulled.
    let keep_vm_id: Option<Uuid> = sqlx::query_scalar("select vm_id from volumes where id = $1")
        .bind(vol_keep)
        .fetch_one(pool)
        .await
        .expect("read kept volume");
    assert_eq!(keep_vm_id, None, "kept volume detached (vm_id null)");
    let keep_exists: bool =
        sqlx::query_scalar("select exists(select 1 from volumes where id = $1)")
            .bind(vol_keep)
            .fetch_one(pool)
            .await
            .expect("read kept volume exists");
    assert!(keep_exists, "kept volume not removed");

    // delete_with_vm volume is removed.
    let drop_exists: bool =
        sqlx::query_scalar("select exists(select 1 from volumes where id = $1)")
            .bind(vol_drop)
            .fetch_one(pool)
            .await
            .expect("read drop volume exists");
    assert!(!drop_exists, "delete_with_vm volume removed");
}

#[tokio::test]
async fn delete_from_never_cloned_vm_is_a_noop() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let (f, addr) = FakePve::start().await;
    let pve = client_for(addr);
    let (id, _) = seed_vm(pool).await;
    let ctx = VmCtx::new(pool.clone(), pve.clone());

    // VM never existed in Proxmox: pool has no such member → find_vm returns None.
    f.on("GET", "/pools/nephos", json!({"members": []}));

    VmProvider
        .delete_inner(&ctx, id)
        .await
        .expect("delete never-cloned");
    // No Proxmox mutations (nothing to stop or delete).
    assert_eq!(f.mutation_count(), 0);
    // But the row/VMID/address are still cleaned up.
    let gone: bool =
        sqlx::query_scalar("select exists(select 1 from virtual_machines where id = $1)")
            .bind(id)
            .fetch_one(pool)
            .await
            .expect("read vm row");
    assert!(!gone);
}

/// A kept and a `delete_with_vm` data volume attached to the VM, each
/// with its `resources` row. Returns `(kept, doomed)`.
async fn seed_volumes(pool: &sqlx::PgPool, vm: Uuid) -> (Uuid, Uuid) {
    let class: Uuid = sqlx::query_scalar("select id from storage_classes limit 1")
        .fetch_one(pool)
        .await
        .expect("class");
    let project: Uuid = sqlx::query_scalar("select project_id from resources limit 1")
        .fetch_one(pool)
        .await
        .expect("project");
    let mut ids = Vec::new();
    for (slot, name, with_vm) in [(1i16, "keep", false), (2, "drop", true)] {
        let v = Uuid::now_v7();
        sqlx::query(
            "insert into resources (id, project_id, kind, name) values ($1, $2, 'volume', $3)",
        )
        .bind(v)
        .bind(project)
        .bind(format!("vol-{name}"))
        .execute(pool)
        .await
        .expect("volume resource");
        sqlx::query("insert into volumes (id, kind, size_gib, storage_class_id, vm_id, scsi_slot, serial, delete_with_vm) values ($1, 'volume', 10, $2, $3, $4, $5, $6)")
            .bind(v)
            .bind(class)
            .bind(vm)
            .bind(slot)
            .bind(format!("sn-{name}"))
            .bind(with_vm)
            .execute(pool)
            .await
            .expect("volume");
        ids.push(v);
    }
    (ids[0], ids[1])
}

async fn count(pool: &sqlx::PgPool, sql: &'static str, id: Uuid) -> i64 {
    sqlx::query_scalar(sql)
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("count")
}

#[tokio::test]
async fn delete_retry_after_a_failure_leaks_nothing() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let (f, addr) = FakePve::start().await;
    let ctx = VmCtx::new(pool.clone(), client_for(addr));
    let vmid = 10001u32;
    let (id, _) = seed_vm(pool).await;
    let (keep, drop) = seed_volumes(pool, id).await;
    pool_member(&f, vmid);
    vm_config(&f, vmid);
    f.on("DELETE", &format!("/nodes/{NODE}/qemu/{vmid}"), json!(UPID));
    task_ok(&f);

    // Inject a failure on the last step of the database phase.
    sqlx::query("create function boom() returns trigger language plpgsql as $$ begin raise exception 'injected'; end $$")
        .execute(pool)
        .await
        .expect("fn");
    sqlx::query("create trigger boom before delete on vmids for each row execute function boom()")
        .execute(pool)
        .await
        .expect("trigger");

    let first = VmProvider.delete_inner(&ctx, id).await;
    assert!(first.is_err(), "the injected failure is propagated");
    // All or nothing: nothing was changed by the failed attempt.
    assert_eq!(
        count(
            pool,
            "select count(*) from virtual_machines where id = $1",
            id
        )
        .await,
        1
    );
    assert_eq!(
        count(pool, "select count(*) from resources where id = $1", drop).await,
        1
    );
    assert_eq!(
        count(pool, "select count(*) from volumes where vm_id = $1", id).await,
        2
    );

    sqlx::query("drop trigger boom on vmids")
        .execute(pool)
        .await
        .expect("drop trigger");
    VmProvider
        .delete_inner(&ctx, id)
        .await
        .expect("retry finishes the cleanup");

    assert_eq!(
        count(
            pool,
            "select count(*) from virtual_machines where id = $1",
            id
        )
        .await,
        0
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("select count(*) from vmids where vmid = 10001")
            .fetch_one(pool)
            .await
            .expect("count"),
        0,
        "VMID released"
    );
    assert_eq!(
        count(pool, "select count(*) from volumes where id = $1", drop).await,
        0
    );
    assert_eq!(
        count(pool, "select count(*) from resources where id = $1", drop).await,
        0,
        "no orphan resources row"
    );
    assert_eq!(
        count(pool, "select count(*) from resources where id = $1", id).await,
        1,
        "engine owns the VM resources row"
    );
    assert_eq!(
        count(
            pool,
            "select count(*) from volumes where id = $1 and vm_id is null and scsi_slot is null",
            keep
        )
        .await,
        1,
        "kept volume survives detached"
    );
}

#[tokio::test]
async fn delete_fails_closed_while_a_kept_volume_is_attached_in_proxmox() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let (f, addr) = FakePve::start().await;
    let ctx = VmCtx::new(pool.clone(), client_for(addr));
    let vmid = 10001u32;
    let (id, _) = seed_vm(pool).await;
    let (_keep, _drop) = seed_volumes(pool, id).await;
    pool_member(&f, vmid);
    f.on(
        "GET",
        &format!("/nodes/{NODE}/qemu/{vmid}/config"),
        json!({"name": "vm-10001", "cores": 2, "tags": TAG, "scsi1": "local-lvm:vm-10001-disk-1"}),
    );
    f.on("DELETE", &format!("/nodes/{NODE}/qemu/{vmid}"), json!(UPID));
    task_ok(&f);

    let out = VmProvider.delete_inner(&ctx, id).await;
    assert!(
        matches!(out, Err(Error::KeptVolumeAttached { .. })),
        "{out:?}"
    );
    assert_eq!(f.mutation_count(), 0, "nothing was sent to Proxmox");
    assert_eq!(
        count(
            pool,
            "select count(*) from virtual_machines where id = $1",
            id
        )
        .await,
        1
    );
}
