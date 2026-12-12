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
    destroy_task_ok(&f, vmid);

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
async fn delete_from_never_cloned_vm_is_a_noop() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let (f, addr) = FakePve::start().await;
    let pve = client_for(addr);
    let (id, vmid) = seed_vm(pool).await;
    let ctx = VmCtx::new(pool.clone(), pve.clone());
    active_tasks(&f, vmid, json!([]));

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

#[tokio::test]
async fn delete_reuses_destroy_upid_when_polling_fails() {
    let (_test, db) = test_db()
        .await
        .expect("destroy retry regression needs Postgres");
    let pool = db.pool();
    let (id, vmid) = seed_vm(pool).await;
    let (f, addr) = FakePve::start().await;
    let ctx = VmCtx::new(pool.clone(), client_for(addr));
    pool_member(&f, vmid);
    vm_config(&f, vmid);
    destroy_task_ok(&f, vmid);
    let task_path = format!("/nodes/{NODE}/tasks/{DESTROY_UPID}/status");
    f.on_status(
        "GET",
        &task_path,
        503,
        json!({"message":"poll unavailable"}),
    );

    assert!(matches!(
        VmProvider.delete_outcome(&ctx, id).await,
        Outcome::Wait(..)
    ));
    let saved = row::load(pool, id)
        .await
        .unwrap()
        .unwrap()
        .status
        .pve_task_upid;
    assert_eq!(saved.as_deref(), Some(DESTROY_UPID));

    // The destroy worker hasn't removed the VM from the pool yet.
    pool_member(&f, vmid);
    assert!(matches!(
        VmProvider.delete_outcome(&ctx, id).await,
        Outcome::Wait(..)
    ));
    assert_eq!(f.mutation_count(), 1);
    assert_eq!(f.mutations()[0].method, Method::DELETE);
    assert_eq!(
        f.inner
            .lock()
            .unwrap()
            .log
            .iter()
            .filter(|r| r.path == task_path)
            .count(),
        2
    );

    f.on(
        "GET",
        &task_path,
        json!({"status":"stopped","exitstatus":"OK"}),
    );
    f.on("GET", "/pools/nephos", json!({"members":[]}));
    assert!(matches!(
        VmProvider.delete_outcome(&ctx, id).await,
        Outcome::Done
    ));
    assert!(row::load(pool, id).await.unwrap().is_none());
    assert_eq!(f.mutation_count(), 1);
}

#[tokio::test]
async fn delete_waits_for_active_node_task_when_submit_response_is_lost() {
    let (_test, db) = test_db()
        .await
        .expect("destroy retry regression needs Postgres");
    let pool = db.pool();
    let (id, vmid) = seed_vm(pool).await;
    let (f, addr) = FakePve::start().await;
    let ctx = VmCtx::new(pool.clone(), client_for(addr));
    pool_member(&f, vmid);
    vm_config(&f, vmid);
    active_tasks(&f, vmid, json!([]));
    f.on_status(
        "DELETE",
        GUEST,
        503,
        json!({"message":"response unavailable"}),
    );

    assert!(matches!(
        VmProvider.delete_outcome(&ctx, id).await,
        Outcome::Wait(..)
    ));
    assert!(
        row::load(pool, id)
            .await
            .unwrap()
            .unwrap()
            .status
            .pve_task_upid
            .is_none()
    );
    active_tasks(&f, vmid, json!([{"upid":DESTROY_UPID}]));
    assert!(matches!(
        VmProvider.delete_outcome(&ctx, id).await,
        Outcome::Wait(..)
    ));
    assert_eq!(f.mutation_count(), 1);

    f.on("GET", "/pools/nephos", json!({"members":[]}));
    active_tasks(&f, vmid, json!([]));
    assert!(matches!(
        VmProvider.delete_outcome(&ctx, id).await,
        Outcome::Done
    ));
    assert_eq!(f.mutation_count(), 1);
}

const BOOT: &str = "local-lvm:vm-10001-disk-0";
const KEEP: &str = "local-lvm:vm-10002-disk-0";
const DROP: &str = "local-lvm:vm-10003-disk-0";
const CONFIG: &str = "/nodes/node-1/qemu/10001/config";
const GUEST: &str = "/nodes/node-1/qemu/10001";

async fn seed_volumes(pool: &sqlx::PgPool, vm: Uuid) -> (Uuid, Uuid) {
    let (storage, class, project): (Uuid, Uuid, Uuid) = sqlx::query_as(
        "select s.id, s.storage_class_id, r.project_id
         from host_storages s cross join resources r where r.id = $1",
    )
    .bind(vm)
    .fetch_one(pool)
    .await
    .unwrap();
    let mut ids = Vec::new();
    for (slot, volume_id, owner_vmid, delete) in
        [(1i16, KEEP, 10002, false), (2, DROP, 10003, true)]
    {
        let id = Uuid::now_v7();
        let name = format!("vol-{slot}");
        let status = json!({
            "placement": {"storage_id": storage, "node": NODE, "storage": "local-lvm",
                          "owner_vmid": owner_vmid, "volume_id": volume_id},
            "disk_created_at": "2026-01-01T00:00:00Z"
        });
        sqlx::query("insert into vmids (vmid, purpose) values ($1, 'volume')")
            .bind(owner_vmid)
            .execute(pool)
            .await
            .unwrap();
        sqlx::query(
            "insert into resources (id, project_id, kind, name, phase, status, observed_generation)
             values ($1, $2, 'volume', $3, 'ready', $4, 1)",
        )
        .bind(id)
        .bind(project)
        .bind(&name)
        .bind(status)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "insert into volumes (id, size_gib, storage_class_id, storage_id, vm_id, scsi_slot,
                                  serial, delete_with_vm)
             values ($1, 10, $2, $3, $4, $5, $6, $7)",
        )
        .bind(id)
        .bind(class)
        .bind(storage)
        .bind(vm)
        .bind(slot)
        .bind(name)
        .bind(delete)
        .execute(pool)
        .await
        .unwrap();
        ids.push(id);
    }
    (ids[0], ids[1])
}

fn attached_disks(f: &FakePve, lose_on_destroy: Option<u32>) {
    pool_member(f, 10001);
    f.on(
        "GET",
        CONFIG,
        json!({"tags":TAG,"digest":"abc","scsi0":BOOT,"scsi1":KEEP,"scsi2":DROP}),
    );
    f.on(
        "GET",
        &format!("{GUEST}/status/current"),
        json!({"status":"stopped"}),
    );
    f.on("PUT", CONFIG, json!(null));
    destroy_task_ok(f, 10001);
    f.on(
        "GET",
        "/cluster/resources",
        json!([{"type":"qemu","node":NODE,"vmid":10001}]),
    );
    f.on(
        "GET",
        "/cluster/status",
        json!([{"type":"cluster","quorate":1}]),
    );
    f.on("GET", "/access/permissions", json!({"/vms":{"VM.Audit":1}}));
    f.on(
        "GET",
        "/nodes/node-1/storage/local-lvm/status",
        json!({"type":"lvmthin","shared":0}),
    );
    f.volume_storage(
        [(BOOT, 10001), (KEEP, 10002), (DROP, 10003)]
            .map(|(volid, vmid)| json!({"volid":volid,"vmid":vmid,"content":"images"}))
            .into(),
        lose_on_destroy,
    );
    // nextid verifies the volume owner each time; the fake ignores the query.
    // Use a route keyed by the full query so each reservation has its own reply.
    for vmid in [10001, 10002, 10003] {
        f.on("GET", &format!("/cluster/nextid?vmid={vmid}"), json!(vmid));
    }
}

async fn detached_phase(pool: &sqlx::PgPool, id: Uuid) -> (String, Option<String>) {
    sqlx::query_as(
        "select r.phase::text, r.error_reason from resources r join volumes v on v.id = r.id
         where r.id = $1 and v.vm_id is null and v.scsi_slot is null",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn delete_jobs(pool: &sqlx::PgPool, id: Uuid) -> i64 {
    sqlx::query_scalar(
        "select count(*) from jobs j join operations o on o.id = j.operation_id
         where j.resource_id = $1 and o.action = 'delete' and j.job_type = 'reconcile'",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn delete_keeps_data_volumes_and_queues_opted_in_volume_once_after_retry() {
    let (_test, db) = test_db()
        .await
        .expect("volume deletion regression needs Postgres");
    let pool = db.pool();
    let (f, addr) = FakePve::start().await;
    let ctx = VmCtx::new(pool.clone(), client_for(addr));
    let (id, _) = seed_vm(pool).await;
    let (keep, drop) = seed_volumes(pool, id).await;
    attached_disks(&f, None);

    // A failure after Proxmox destroy rolls back the database cleanup and job.
    sqlx::query("create function boom() returns trigger language plpgsql as $$ begin raise exception 'injected'; end $$")
        .execute(pool).await.unwrap();
    sqlx::query("create trigger boom before delete on vmids for each row execute function boom()")
        .execute(pool)
        .await
        .unwrap();

    let first = VmProvider.delete_inner(&ctx, id).await;
    assert!(matches!(first, Err(Error::Ipam(_))), "{first:?}");
    assert_eq!(delete_jobs(pool, drop).await, 0);
    let still_attached: i64 = sqlx::query_scalar("select count(*) from volumes where vm_id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(still_attached, 2);

    sqlx::query("drop trigger boom on vmids")
        .execute(pool)
        .await
        .unwrap();
    VmProvider.delete_inner(&ctx, id).await.unwrap();
    VmProvider.delete_inner(&ctx, id).await.unwrap();

    let mutations = f.mutations();
    assert_eq!(mutations.len(), 3);
    for request in &mutations[..2] {
        assert_eq!(request.method, Method::PUT);
        assert_eq!(request.path, CONFIG);
    }
    assert!(
        mutations[..2]
            .iter()
            .any(|r| r.body.contains("delete=scsi1"))
    );
    assert!(
        mutations[..2]
            .iter()
            .any(|r| r.body.contains("delete=scsi2"))
    );
    assert!(mutations[..2].iter().all(|r| r.body.contains("digest=abc")));
    assert_eq!(mutations[2].method, Method::DELETE);
    assert_eq!(mutations[2].path, GUEST);

    let content = ctx
        .pve
        .storage_content(NODE, "local-lvm", None)
        .await
        .unwrap();
    assert_eq!(
        content
            .iter()
            .map(|disk| disk.volid.as_str())
            .collect::<Vec<_>>(),
        [KEEP, DROP]
    );
    let vmids: Vec<i32> =
        sqlx::query_scalar("select vmid from vmids where vmid >= 10001 order by vmid")
            .fetch_all(pool)
            .await
            .unwrap();
    assert_eq!(vmids, [10002, 10003]);
    assert_eq!(detached_phase(pool, keep).await, ("ready".into(), None));
    assert_eq!(detached_phase(pool, drop).await, ("deleting".into(), None));
    assert_eq!(delete_jobs(pool, keep).await, 0);
    assert_eq!(delete_jobs(pool, drop).await, 1);
}

#[tokio::test]
async fn delete_marks_missing_backing_disk_failed() {
    let (_test, db) = test_db()
        .await
        .expect("volume deletion regression needs Postgres");
    let pool = db.pool();
    let (f, addr) = FakePve::start().await;
    let ctx = VmCtx::new(pool.clone(), client_for(addr));
    let (id, _) = seed_vm(pool).await;
    let (keep, _) = seed_volumes(pool, id).await;
    attached_disks(&f, Some(10002));
    VmProvider.delete_inner(&ctx, id).await.unwrap();

    let (phase, reason) = detached_phase(pool, keep).await;
    assert_eq!(phase, "error");
    assert_eq!(
        reason.unwrap(),
        format!("Backing disk missing after Virtual Machine deletion: {KEEP}")
    );
    let reservation: bool = sqlx::query_scalar(
        "select exists(select 1 from vmids where vmid = 10002 and purpose = 'volume')",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(reservation);
}

#[tokio::test]
async fn delete_refuses_to_destroy_guest_when_detach_fails() {
    let (_test, db) = test_db()
        .await
        .expect("volume deletion regression needs Postgres");
    let pool = db.pool();
    let (f, addr) = FakePve::start().await;
    let ctx = VmCtx::new(pool.clone(), client_for(addr));
    let (id, _) = seed_vm(pool).await;
    seed_volumes(pool, id).await;
    attached_disks(&f, None);
    f.on_status("PUT", CONFIG, 409, json!({"message":"digest mismatch"}));

    let out = VmProvider.delete_inner(&ctx, id).await;
    assert!(
        matches!(
            out,
            Err(Error::Volume(nephos_prov_volume::Error::Pve(
                pve_client::Error::Api { status: 409, .. }
            )))
        ),
        "{out:?}"
    );
    let mutations = f.mutations();
    assert_eq!(mutations.len(), 1);
    assert_eq!(mutations[0].method, Method::PUT);
    assert_eq!(mutations[0].path, CONFIG);
}

#[tokio::test]
async fn delete_waits_for_independently_deleted_volume_row() {
    let (_test, db) = test_db()
        .await
        .expect("volume deletion regression needs Postgres");
    let pool = db.pool();
    let (f, addr) = FakePve::start().await;
    let ctx = VmCtx::new(pool.clone(), client_for(addr));
    let (id, vmid) = seed_vm(pool).await;
    let (_, drop) = seed_volumes(pool, id).await;
    attached_disks(&f, None);
    sqlx::query("update volumes set storage_id = null where id = $1")
        .bind(drop)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("update resources set status = '{}' where id = $1")
        .bind(drop)
        .execute(pool)
        .await
        .unwrap();
    vm_status_running(&f, vmid);
    let invalid = VmProvider.delete_inner(&ctx, id).await;
    assert!(matches!(
        invalid,
        Err(Error::Volume(nephos_prov_volume::Error::Attachment(volume))) if volume == drop
    ));
    assert!(
        f.mutations().is_empty(),
        "unverified identity leaves the guest running"
    );

    // Simulate guest destruction and a volume delete that cleared placement
    // before the engine finalized the resource row.
    f.on("GET", "/pools/nephos", json!({"members":[]}));
    sqlx::query("update resources set deleting_at = now() where id = $1")
        .bind(drop)
        .execute(pool)
        .await
        .unwrap();

    let mut resource = stopped_resource(id);
    resource.status.vmid = vmid;
    let outcome = nephos_core::provider::Provider::delete(&VmProvider, &ctx, &mut resource).await;
    assert!(matches!(outcome, Outcome::Wait(..)), "{outcome:?}");

    sqlx::query("delete from resources where id = $1")
        .bind(drop)
        .execute(pool)
        .await
        .unwrap();
    VmProvider.delete_inner(&ctx, id).await.unwrap();
    assert!(f.mutations().is_empty());
}

#[tokio::test]
async fn clearing_or_deleting_a_vm_removes_its_job() {
    let (_test, db) = test_db()
        .await
        .expect("backup schedule lifecycle needs Postgres");
    let pool = db.pool();
    let (id, vmid) = seed_vm(pool).await;
    let (fake, addr) = FakePve::start().await;
    let ctx = VmCtx::new(pool.clone(), client_for(addr));
    let marker = format!("nephos-vm-{id}");
    let path = format!("/cluster/backup/{marker}");
    let jobs = json!([
        {"id": marker, "comment": marker, "vmid": vmid.to_string()},
        {"id": "hand-made", "vmid": vmid.to_string()}
    ]);

    // A just-cleared setting still needs its job removed, even after a restart.
    fake.on("GET", "/cluster/backup", jobs.clone())
        .on("DELETE", &path, Value::Null);
    sqlx::query("update virtual_machines set backup_schedule_managed = true where id = $1")
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    crate::sync_vm_backup_schedule(pool, &ctx.pve, id)
        .await
        .unwrap();
    crate::sync_vm_backup_schedule(pool, &ctx.pve, id)
        .await
        .unwrap();
    assert_eq!(fake.mutation_count(), 1);

    // Now delete a VM that has a schedule and a job but whose guest is gone.
    sqlx::query(
        "update virtual_machines set backup_schedule_managed = true,
         backup_schedule = '{\"time\":\"01:00\",\"keep\":2}' where id = $1",
    )
    .bind(id)
    .execute(pool)
    .await
    .unwrap();
    fake.on("GET", "/pools/nephos", json!({"members": []}));
    active_tasks(&fake, vmid, json!([]));
    VmProvider.delete_inner(&ctx, id).await.unwrap();
    VmProvider.delete_inner(&ctx, id).await.unwrap();
    assert_eq!(fake.mutation_count(), 2);
    assert!(
        fake.mutations()
            .iter()
            .all(|r| r.method == Method::DELETE && r.path == path)
    );
}
