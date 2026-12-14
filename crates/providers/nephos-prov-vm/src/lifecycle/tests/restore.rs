//! Reconcile a snapshot restore through the guarded client and test its rollback.

use super::*;
use nephos_core::condition::ConditionType;
use nephos_core::provider::Provider as _;
use sqlx::PgPool;

const DISKS: &str = "/nodes/node-1/storage/local-lvm/content";
const CLONE: &str = "/nodes/node-1/qemu/10002/clone";
const CLONE_TASK: &str = "UPID:node-1:0003A2F1:00F4B5C2:6750A1B3:qmclone:10002:nephos@pve!panel:";

fn recovery_client(addr: SocketAddr) -> pve_client::PveClient {
    let mut config =
        pve_client::Config::new(&format!("http://{addr}"), "nephos@pve!panel", "secret")
            .unwrap()
            .with_recovery_token("recovery@pve!cleanup", "recovery-secret")
            .unwrap();
    config.task_poll_interval = Duration::from_millis(5);
    pve_client::PveClient::new(config).unwrap()
}

async fn seed_restore(pool: &PgPool) -> (Uuid, Uuid, Uuid) {
    let (dest, _) = seed_vm(pool).await;
    let source = Uuid::now_v7();
    sqlx::query(
        "insert into resources (id, project_id, kind, name)
                 select $1, project_id, kind, 'source' from resources where id = $2",
    )
    .bind(source)
    .bind(dest)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("insert into vmids (vmid, purpose) values (10002, 'vm')")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "insert into virtual_machines (id, vmid, subnet_id, host_id, image_build_id,
         boot_storage_class_id, boot_storage_id, vcpu, memory_mib, boot_disk_gib, mac_address,
         login_user, private_ip)
         select $1, 10002, subnet_id, host_id, image_build_id, boot_storage_class_id,
         boot_storage_id, vcpu, memory_mib, boot_disk_gib, '02:00:00:00:00:02', login_user,
         '172.16.5.3' from virtual_machines where id = $2",
    )
    .bind(source)
    .bind(dest)
    .execute(pool)
    .await
    .unwrap();
    let snapshot: Uuid = sqlx::query_scalar(
        "insert into snapshots (vm_id, pve_name) values ($1, 'recovery') returning id",
    )
    .bind(source)
    .fetch_one(pool)
    .await
    .unwrap();
    sqlx::query("update virtual_machines set restore_snapshot_id = $2, desired_power = 'stopped' where id = $1")
        .bind(dest).bind(snapshot).execute(pool).await.unwrap();
    (dest, source, snapshot)
}

fn source_pve(f: &FakePve, source: Uuid) {
    pool_member(f, 10002);
    f.on("GET", "/nodes/node-1/qemu/10001/firewall/rules", json!([]));
    f.on("GET", DISKS, json!([]))
        .on("GET", "/nodes/node-1/tasks", json!([]));
    active_tasks(f, 10002, json!([]));
    f.on(
        "GET",
        "/cluster/status",
        json!([{"type":"cluster","name":"example","quorate":1}]),
    )
    .on("GET", "/cluster/nextid", json!(10001))
    .on(
        "GET",
        "/nodes/node-1/qemu/10002/config",
        json!({"tags":TAG,"description":format!("nephos-uid-{source}")}),
    )
    .on(
        "GET",
        "/nodes/node-1/qemu/10002/snapshot/recovery/config",
        json!({"tags":TAG,"description":format!("nephos-uid-{source}"),"cores":2,"memory":4096,
                   "scsi0":"local-lvm:vm-10002-disk-0,size=20G",
                   "ide2":"local-lvm:vm-10002-cloudinit,media=cdrom"}),
    );
}

#[tokio::test]
async fn restore_checks_reserved_vmid_after_a_lost_reply_and_configures_only_the_copy() {
    let Some((_test, db)) = test_db().await else {
        assert!(std::env::var_os("NEPHOS_TEST_ADMIN_URL").is_none());
        return;
    };
    let (dest, source, snapshot) = seed_restore(db.pool()).await;
    let (f, addr) = FakePve::start().await;
    source_pve(&f, source);
    // The clone succeeded, but the response body was lost.
    f.on_status("POST", CLONE, 200, Value::Null);
    let ctx = VmCtx::new(db.pool().clone(), client_for(addr));
    let mut r = stopped_resource(dest);

    assert!(matches!(
        VmProvider.reconcile(&ctx, &mut r).await,
        Outcome::Wait(..)
    ));
    assert_eq!(f.mutation_count(), 1);
    let clone = &f.mutations()[0];
    assert_eq!(clone.path, CLONE);
    for field in [
        "newid=10001",
        "full=1",
        "pool=nephos",
        "snapname=recovery",
        &format!("description=nephos-uid-{dest}"),
    ] {
        assert!(
            clone.body.split('&').any(|value| value == field),
            "{}",
            clone.body
        );
    }

    // The copy occupies its VMID before PVE makes it a pool member.
    f.on_status(
        "GET",
        "/cluster/nextid",
        400,
        json!({"data":null,"message":"Parameter verification failed.","errors":{"vmid":"VM 10001 already exists"}}),
    );
    assert!(matches!(
        VmProvider.reconcile(&ctx, &mut r).await,
        Outcome::Wait(..)
    ));
    assert_eq!(f.mutation_count(), 1);

    f.on(
        "GET",
        "/pools/nephos",
        json!({"members":[
            {"vmid":10001,"type":"qemu","node":NODE}, {"vmid":10002,"type":"qemu","node":NODE}
        ]}),
    );
    f.on(
        "GET",
        "/nodes/node-1/qemu/10001/config",
        json!({"tags":TAG,"description":format!("nephos-uid-{dest}")}),
    );
    assert!(matches!(
        VmProvider.reconcile(&ctx, &mut r).await,
        Outcome::Progress(_)
    ));
    assert!(r.condition(&ConditionType::Cloned).is_some());
    assert_eq!(f.mutation_count(), 1);

    vm_config(&f, 10001);
    f.on(
        "GET",
        "/nodes/node-1/qemu/10001/config",
        json!({"tags":TAG,"description":format!("nephos-uid-{dest}")}),
    )
    .on("GET", "/nodes/node-1/storage/local-lvm/content", json!([]))
    .on("PUT", "/nodes/node-1/qemu/10001/config", Value::Null);
    assert!(matches!(
        VmProvider.reconcile(&ctx, &mut r).await,
        Outcome::Progress(_)
    ));
    let configure = &f.mutations()[1];
    assert_eq!(configure.path, "/nodes/node-1/qemu/10001/config");
    assert!(configure.body.contains("net0="));
    let mac = crate::MacAddress::from_uuid(dest)
        .to_string()
        .to_ascii_uppercase();
    f.on("GET", "/nodes/node-1/qemu/10001/config", json!({
        "name":"web-1", "cores":2, "memory":4096, "cpu":"x86-64-v3", "hotplug":"1",
        "net0":format!("virtio={mac},bridge=nxsub1"), "description":format!("nephos-uid-{dest}"),
        "tags":format!("{TAG};nephos-uid-{dest}"),
    }));
    assert!(matches!(
        VmProvider.reconcile(&ctx, &mut r).await,
        Outcome::Progress(_)
    ));
    assert!(r.condition(&ConditionType::Configured).is_some());
    assert!(f.mutations()[2].body.contains("ipconfig0=ip%3Ddhcp"));
    assert!(matches!(
        VmProvider.reconcile(&ctx, &mut r).await,
        Outcome::Done
    ));
    assert_eq!(r.phase, Phase::Ready);
    assert_eq!(r.status.power_state, VmPowerState::Stopped);
    assert!(
        f.mutations()
            .iter()
            .all(|request| request.path == CLONE
                || request.path == "/nodes/node-1/qemu/10001/config")
    );
    let untouched: bool = sqlx::query_scalar(
        "select exists (select 1 from snapshots s join virtual_machines v on v.id = s.vm_id
         where s.id = $1 and v.id = $2 and s.pve_name = 'recovery' and v.vmid = 10002
         and host(v.private_ip) = '172.16.5.3')",
    )
    .bind(snapshot)
    .bind(source)
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert!(untouched);
}

#[tokio::test]
async fn restore_failure_releases_the_vmid_address_and_quota_reservation() {
    let Some((_test, db)) = test_db().await else {
        assert!(std::env::var_os("NEPHOS_TEST_ADMIN_URL").is_none());
        return;
    };
    let (dest, source, snapshot) = seed_restore(db.pool()).await;
    let (f, addr) = FakePve::start().await;
    source_pve(&f, source);
    f.on("POST", CLONE, json!(CLONE_TASK)).on(
        "GET",
        &format!("/nodes/{NODE}/tasks/{CLONE_TASK}/status"),
        json!({"status":"stopped","exitstatus":"clone failed"}),
    );
    active_tasks(&f, 10001, json!([]));
    let ctx = VmCtx::new(db.pool().clone(), client_for(addr));
    let mut r = stopped_resource(dest);
    assert!(matches!(
        VmProvider.reconcile(&ctx, &mut r).await,
        Outcome::Wait(..)
    ));
    assert!(matches!(
        VmProvider.reconcile(&ctx, &mut r).await,
        Outcome::Failed(_)
    ));

    assert_released(db.pool(), dest, source, snapshot).await;
    assert_eq!(f.mutation_count(), 1);
}

async fn assert_released(pool: &PgPool, dest: Uuid, source: Uuid, snapshot: Uuid) {
    let (allocated, counts_quota, original_snapshot): (bool, bool, bool) = sqlx::query_as(
        "select exists (select 1 from vmids where vmid = 10001),
                exists (select 1 from virtual_machines where id = $1),
                exists (select 1 from snapshots where id = $2 and vm_id = $3)",
    )
    .bind(dest)
    .bind(snapshot)
    .bind(source)
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(!allocated && !counts_quota && original_snapshot);
}

#[tokio::test]
async fn lost_clone_reply_recovers_a_failed_task_and_releases_after_disk_cleanup() {
    let Some((_test, db)) = test_db().await else {
        assert!(std::env::var_os("NEPHOS_TEST_ADMIN_URL").is_none());
        return;
    };
    let (dest, source, snapshot) = seed_restore(db.pool()).await;
    let (f, addr) = FakePve::start().await;
    source_pve(&f, source);
    active_tasks(&f, 10001, json!([]));
    f.on_status("POST", CLONE, 200, Value::Null);
    let ctx = VmCtx::new(db.pool().clone(), recovery_client(addr));
    let mut r = stopped_resource(dest);

    assert!(matches!(
        VmProvider.reconcile(&ctx, &mut r).await,
        Outcome::Wait(..)
    ));
    let (submitted, source_vmid, checkpoint): (OffsetDateTime, i32, Option<String>) =
        sqlx::query_as(
            "select restore_clone_submitted_at, restore_clone_source_vmid, pve_task_upid
                        from virtual_machines where id = $1",
        )
        .bind(dest)
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!((source_vmid, checkpoint), (10002, None));
    assert_eq!(f.mutation_count(), 1);
    let time = submitted.unix_timestamp();
    let clone = format!("UPID:{NODE}:0003A2F1:00F4B5C2:{time:X}:qmclone:10002:nephos@pve!panel:");
    let other = format!("UPID:{NODE}:0003A2F2:00F4B5C2:{time:X}:qmclone:10002:nephos@pve!panel:");
    f.on(
        "GET",
        "/nodes/node-1/tasks",
        json!([{"upid":other}, {"upid":clone}]),
    )
    .on(
        "GET",
        &format!("/nodes/{NODE}/tasks/{other}/log"),
        json!([{"t":"creating a clone of VM 10002 with ID 10003"}]),
    )
    .on(
        "GET",
        &format!("/nodes/{NODE}/tasks/{clone}/log"),
        json!([{"t":"creating a clone of VM 10002 with ID 10001"}]),
    )
    .on(
        "GET",
        &format!("/nodes/{NODE}/tasks/{clone}/status"),
        json!({"status":"stopped","exitstatus":"clone failed"}),
    );
    assert!(matches!(
        VmProvider.reconcile(&ctx, &mut r).await,
        Outcome::Wait(..)
    ));
    let checkpoint: String =
        sqlx::query_scalar("select pve_task_upid from virtual_machines where id = $1")
            .bind(dest)
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!(checkpoint, clone);

    let disk = "local-lvm:vm-10001-disk-0";
    let delete_task = format!(
        "UPID:{NODE}:0003A2F3:00F4B5C2:{time:X}:imgdel:10001@local-lvm:recovery@pve!cleanup:"
    );
    f.on_seq(
        "GET",
        DISKS,
        vec![
            json!([{"vmid":10001,"volid":disk,"content":"images"}]),
            json!([]),
        ],
    )
    .on(
        "GET",
        "/cluster/resources",
        json!([
            {"node":"node-2","type":"qemu","vmid":10002,"id":"qemu/10002"}
        ]),
    )
    .on("GET", "/access/permissions", json!({"/vms":{"VM.Audit":1}}))
    .on("GET", "/nodes/node-2/qemu/10002/config", json!({}))
    .on("DELETE", &format!("{DISKS}/{disk}"), json!(delete_task))
    .on(
        "GET",
        &format!("/nodes/{NODE}/tasks/{delete_task}/status"),
        json!({"status":"stopped","exitstatus":"OK"}),
    );
    assert!(matches!(
        VmProvider.reconcile(&ctx, &mut r).await,
        Outcome::Failed(_)
    ));
    assert_released(db.pool(), dest, source, snapshot).await;
    let writes = f.mutations();
    assert_eq!(writes.len(), 2);
    assert_eq!(writes[0].path, CLONE);
    assert_eq!(writes[1].path, format!("{DISKS}/{disk}"));
    assert!(
        !f.inner
            .lock()
            .unwrap()
            .log
            .iter()
            .any(|req| { req.path == format!("/nodes/{NODE}/tasks/{other}/status") })
    );
}

#[tokio::test]
async fn expired_clone_retries_failed_disk_cleanup_before_releasing() {
    let Some((_test, db)) = test_db().await else {
        assert!(std::env::var_os("NEPHOS_TEST_ADMIN_URL").is_none());
        return;
    };
    let (dest, source, snapshot) = seed_restore(db.pool()).await;
    let (f, addr) = FakePve::start().await;
    source_pve(&f, source);
    active_tasks(&f, 10001, json!([]));
    f.on_status("POST", CLONE, 200, Value::Null);
    let ctx = VmCtx::new(db.pool().clone(), recovery_client(addr));
    let mut r = stopped_resource(dest);
    for _ in 0..2 {
        assert!(matches!(
            VmProvider.reconcile(&ctx, &mut r).await,
            Outcome::Wait(..)
        ));
    }
    sqlx::query("update virtual_machines set restore_clone_submitted_at = now() - interval '3 minutes' where id = $1")
        .bind(dest).execute(db.pool()).await.unwrap();
    let disk = "local-lvm:vm-10001-disk-0";
    let disk_path = format!("{DISKS}/{disk}");
    let failed =
        "UPID:node-1:0003A2F3:00F4B5C2:6750A1B3:imgdel:10001@local-lvm:recovery@pve!cleanup:";
    let succeeded =
        "UPID:node-1:0003A2F4:00F4B5C2:6750A1B3:imgdel:10001@local-lvm:recovery@pve!cleanup:";
    let present = json!([{"vmid":10001,"volid":disk,"content":"images"}]);
    f.on_seq("GET", DISKS, vec![present.clone(), present, json!([])])
        .on("GET", "/cluster/resources", json!([]))
        .on("GET", "/access/permissions", json!({"/vms":{"VM.Audit":1}}))
        .on_seq("DELETE", &disk_path, vec![json!(failed), json!(succeeded)])
        .on(
            "GET",
            &format!("/nodes/{NODE}/tasks/{failed}/status"),
            json!({"status":"stopped","exitstatus":"storage temporarily unavailable"}),
        )
        .on(
            "GET",
            &format!("/nodes/{NODE}/tasks/{succeeded}/status"),
            json!({"status":"stopped","exitstatus":"OK"}),
        );

    let outcome = VmProvider.reconcile(&ctx, &mut r).await;
    assert!(
        matches!(outcome, Outcome::Wait(_, delay) if !delay.is_zero()),
        "{outcome:?}"
    );
    let reserved: bool = sqlx::query_scalar(
        "select exists (select 1 from virtual_machines v join vmids i on i.vmid = v.vmid
         where v.id = $1 and v.private_ip is not null and v.pve_task_upid is null)",
    )
    .bind(dest)
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert!(reserved);
    assert_eq!(f.mutations().len(), 2);

    assert!(matches!(
        VmProvider.reconcile(&ctx, &mut r).await,
        Outcome::Failed(_)
    ));
    assert_released(db.pool(), dest, source, snapshot).await;
    let writes = f.mutations();
    assert_eq!(writes.len(), 3);
    assert_eq!(writes[0].path, CLONE);
    assert!(writes[1..].iter().all(|request| request.path == disk_path));
    assert!(
        ctx.pve
            .storage_content(NODE, "local-lvm", None)
            .await
            .unwrap()
            .is_empty()
    );
}
