//! Tests for restart, power state sync and failed power ops.

use super::*;

// ---- restart ---------------------------------------------------------

#[tokio::test]
async fn restart_stops_then_starts() {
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
    // The fake flips status/current as the power POSTs land.
    f.on(
        "POST",
        &format!("/nodes/{NODE}/qemu/{vmid}/status/start"),
        json!(UPID),
    );
    task_ok(&f);

    let mut row = row::load(&ctx.pool, id).await.expect("load").expect("row");
    let mut r = stopped_resource(id);
    r.status.vmid = vmid;
    row.status.power_state = VmPowerState::Running;
    r.status.power_state = VmPowerState::Running;
    r.spec.desired_power = DesiredPower::Restarting;

    let now = now();
    // First pass: restarting + running → stop.
    let o1 = VmProvider
        .step_power(&ctx, &mut r, &mut row, now)
        .await
        .expect("restart pass 1");
    assert!(matches!(o1, Outcome::Progress(step) if step.name == "stop"));
    assert_eq!(r.status.power_state, VmPowerState::Stopped);
    // desired_power still Restarting (stop hasn't finished observing).
    assert_eq!(r.spec.desired_power, DesiredPower::Restarting);

    // Second pass: restarting + stopped → start, desired resets to Running.
    let o2 = VmProvider
        .step_power(&ctx, &mut r, &mut row, now)
        .await
        .expect("restart pass 2");
    assert!(matches!(o2, Outcome::Progress(step) if step.name == "start"));
    assert_eq!(r.status.power_state, VmPowerState::Running);
    assert_eq!(r.spec.desired_power, DesiredPower::Running);

    // Stop and start each sent exactly one mutation.
    let stops = f
        .mutations()
        .iter()
        .filter(|r| r.path.contains("/status/stop"))
        .count();
    let starts = f
        .mutations()
        .iter()
        .filter(|r| r.path.contains("/status/start"))
        .count();
    assert_eq!(stops, 1);
    assert_eq!(starts, 1);
}

// ---- power state sync ------------------------------------------------

#[tokio::test]
async fn sync_power_state_updates_power_and_uptime() {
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
    vm_status_running(&f, vmid); // includes uptime: 100

    let mut row = row::load(&ctx.pool, id).await.expect("load").expect("row");
    let mut r = stopped_resource(id);
    r.status.vmid = vmid;
    r.status.power_state = VmPowerState::Stopped;

    let status = crate::sync_power_state(&ctx, &mut r, &mut row)
        .await
        .expect("sync")
        .expect("vm present");
    assert_eq!(status.power(), PowerState::Running);
    assert_eq!(r.status.power_state, VmPowerState::Running);
    assert_eq!(row.status.power_state, VmPowerState::Running);
    // Uptime comes from status/current (100 seconds in vm_status_running)
    assert_eq!(r.status.uptime, Some(100.0));
}

#[tokio::test]
async fn sync_power_state_missing_vm_becomes_stopped() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let (f, addr) = FakePve::start().await;
    let pve = client_for(addr);
    let vmid = 10001u32;
    let (id, _) = seed_vm(pool).await;
    let ctx = VmCtx::new(pool.clone(), pve.clone());

    // VM is in the DB but not in Proxmox: find_vm returns None.
    f.on("GET", "/pools/nephos", json!({"members": []}));

    let mut row = row::load(&ctx.pool, id).await.expect("load").expect("row");
    row.status.power_state = VmPowerState::Running;
    let mut r = stopped_resource(id);
    r.status.vmid = vmid;
    r.status.power_state = VmPowerState::Running;

    let status = crate::sync_power_state(&ctx, &mut r, &mut row)
        .await
        .expect("sync");
    assert!(status.is_none());
    assert_eq!(r.status.power_state, VmPowerState::Stopped);
}

// ---- review fixes ------------------------------------------------------

async fn db_power(pool: &sqlx::PgPool, id: Uuid) -> (String, String) {
    sqlx::query_as("select power_state::text, desired_power from virtual_machines where id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("read power")
}

/// One reconcile pass as `reconcile_inner` does it: re-read the row, sync
/// from Proxmox, run the power step.
async fn power_pass(ctx: &VmCtx, id: Uuid, r: &mut Resource<VmSpec, VmStatus>) -> Outcome {
    let mut row = row::load(&ctx.pool, id).await.expect("load").expect("row");
    r.spec = row.spec.clone();
    r.status = row.status.clone();
    crate::sync_power_state(ctx, r, &mut row)
        .await
        .expect("sync");
    VmProvider
        .step_power(ctx, r, &mut row, now())
        .await
        .expect("power pass")
}

#[tokio::test]
async fn restart_runs_once_across_reconcile_passes() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let (f, addr) = FakePve::start().await;
    let ctx = VmCtx::new(pool.clone(), client_for(addr));
    let vmid = 10001u32;
    let (id, _) = seed_vm(pool).await;
    sqlx::query("update virtual_machines set power_state = 'running', desired_power = 'restarting' where id = $1")
        .bind(id)
        .execute(pool)
        .await
        .expect("request restart");
    pool_member(&f, vmid);
    vm_config(&f, vmid);
    vm_status_running(&f, vmid);
    for action in ["stop", "start"] {
        f.on(
            "POST",
            &format!("/nodes/{NODE}/qemu/{vmid}/status/{action}"),
            json!(UPID),
        );
    }
    task_ok(&f);

    let mut r = stopped_resource(id);
    for _ in 0..5 {
        power_pass(&ctx, id, &mut r).await;
    }
    let count = |what: &str| {
        f.mutations()
            .iter()
            .filter(|m| m.path.contains(what))
            .count()
    };
    assert_eq!(count("/status/stop"), 1, "one stop");
    assert_eq!(count("/status/start"), 1, "one start");
    assert_eq!(
        db_power(pool, id).await,
        ("running".to_owned(), "running".to_owned()),
        "desired_power is persisted back to running"
    );
}

#[tokio::test]
async fn stop_failure_does_not_record_stopped() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let (f, addr) = FakePve::start().await;
    let ctx = VmCtx::new(pool.clone(), client_for(addr));
    let vmid = 10001u32;
    let (id, _) = seed_vm(pool).await;
    sqlx::query("update virtual_machines set power_state = 'running' where id = $1")
        .bind(id)
        .execute(pool)
        .await
        .expect("running");
    pool_member(&f, vmid);
    vm_config(&f, vmid);
    vm_status_running(&f, vmid);
    f.on(
        "POST",
        &format!("/nodes/{NODE}/qemu/{vmid}/status/stop"),
        json!(UPID),
    );
    f.on(
        "GET",
        &format!("/nodes/{NODE}/tasks/{UPID}/status"),
        json!({"status": "stopped", "exitstatus": "ERROR: boom"}),
    );
    let mut row = row::load(&ctx.pool, id).await.expect("load").expect("row");
    let mut r = stopped_resource(id);
    r.status.power_state = VmPowerState::Running;
    let out = VmProvider.step_stop(&ctx, &mut r, &mut row, now()).await;
    assert!(out.is_err(), "the failed task is an error");
    assert_eq!(
        db_power(pool, id).await.0,
        "running",
        "not recorded stopped"
    );
}

#[tokio::test]
async fn stopped_vm_has_no_uptime() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let (f, addr) = FakePve::start().await;
    let ctx = VmCtx::new(pool.clone(), client_for(addr));
    let vmid = 10001u32;
    let (id, _) = seed_vm(pool).await;
    pool_member(&f, vmid);
    vm_config(&f, vmid); // stopped (includes uptime: null)
    let mut row = row::load(&ctx.pool, id).await.expect("load").expect("row");
    let mut r = stopped_resource(id);
    r.status.uptime = Some(500.0);
    row.status.uptime = Some(500.0);
    crate::sync_power_state(&ctx, &mut r, &mut row)
        .await
        .expect("sync");
    assert_eq!(r.status.uptime, None);
    assert_eq!(row.status.uptime, None);
}

/// `reconcile` end to end (through `reconcile_inner`) for a VM that is
/// Ready and wanted stopped, while its stop task fails for good.
#[tokio::test]
async fn failed_power_op_on_a_ready_vm_keeps_its_address_and_vmid() {
    use nephos_core::condition::{Condition, ConditionStatus, ConditionType};
    use nephos_core::provider::Provider;
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let (f, addr) = FakePve::start().await;
    let ctx = VmCtx::new(pool.clone(), client_for(addr));
    let vmid = 10001u32;
    let (id, _) = seed_vm(pool).await;
    sqlx::query("update virtual_machines set power_state = 'running', desired_power = 'stopped' where id = $1")
        .bind(id)
        .execute(pool)
        .await
        .expect("running, wanted stopped");
    let mac = crate::mac::MacAddress::from_uuid(id);
    pool_member(&f, vmid);
    f.on("GET", "/nodes/node-1/qemu/10001/firewall/rules", json!([]));
    // A config that already matches the spec, so reconcile gets to the
    // power step.
    f.on(
        "GET",
        &format!("/nodes/{NODE}/qemu/{vmid}/config"),
        json!({
            "name": "web-1", "cores": 2, "memory": 4096, "cpu": "x86-64-v3",
            "hotplug": 1, "tags": format!("{TAG};nephos-uid-{id}"),
            "description": format!("nephos-uid-{id}"),
            "net0": format!("virtio,bridge=nxsub1,macaddr={mac}"),
        }),
    );
    f.on(
        "GET",
        &format!("/nodes/{NODE}/storage/local-lvm/content"),
        json!([]),
    );
    vm_status_running(&f, vmid);
    f.on(
        "POST",
        &format!("/nodes/{NODE}/qemu/{vmid}/status/stop"),
        json!(UPID),
    );
    f.on(
        "GET",
        &format!("/nodes/{NODE}/tasks/{UPID}/status"),
        json!({"status": "stopped", "exitstatus": "ERROR: boom"}),
    );

    let mut r = stopped_resource(id);
    let now = now();
    for ty in [
        ConditionType::Placed,
        ConditionType::Cloned,
        ConditionType::Configured,
        ConditionType::Ready,
    ] {
        r.set_condition(Condition::new(ty, ConditionStatus::True, r.generation, now));
    }
    let out = VmProvider.reconcile(&ctx, &mut r).await;
    assert!(matches!(out, Outcome::Failed(_)), "{out:?}");
    let (ip, held): (Option<String>, i64) = (
        sqlx::query_scalar("select private_ip::text from virtual_machines where id = $1")
            .bind(id)
            .fetch_one(pool)
            .await
            .expect("ip"),
        sqlx::query_scalar("select count(*) from vmids where vmid = 10001")
            .fetch_one(pool)
            .await
            .expect("vmid"),
    );
    assert_eq!(ip.as_deref(), Some("172.16.5.2/32"), "address kept");
    assert_eq!(held, 1, "VMID kept");
    let upid: Option<String> =
        sqlx::query_scalar("select pve_task_upid from virtual_machines where id = $1")
            .bind(id)
            .fetch_one(pool)
            .await
            .expect("upid");
    assert_eq!(upid, None, "the dead task is not waited on again");
}
