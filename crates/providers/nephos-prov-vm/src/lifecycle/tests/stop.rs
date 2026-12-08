//! Tests for the stop and graceful shutdown power steps.

use super::*;

// ---- stop ------------------------------------------------------------

#[tokio::test]
async fn stop_turns_running_vm_off() {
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

    let mut row = row::load(&ctx.pool, id).await.expect("load").expect("row");
    let mut r = stopped_resource(id);
    r.status.vmid = vmid;
    r.status.power_state = VmPowerState::Running;

    let now = now();
    let outcome = VmProvider
        .step_stop(&ctx, &mut r, &mut row, now)
        .await
        .expect("stop");
    assert!(matches!(outcome, Outcome::Progress(step) if step.name == "stop"));
    assert_eq!(r.status.power_state, VmPowerState::Stopped);

    // Second call: already stopped → skipped, no new stop request.
    let before = r.status.power_state;
    let outcome = VmProvider
        .step_stop(&ctx, &mut r, &mut row, now)
        .await
        .expect("stop again");
    assert!(
        matches!(outcome, Outcome::Progress(step) if step.name == "stop" && step.outcome == StepOutcome::Skipped)
    );
    assert_eq!(r.status.power_state, before);
    // Shutdown is unrouted here (refused), then the hard stop; the
    // skipped second call adds nothing.
    assert_eq!(f.mutation_count(), 2);
}

fn sd_upid() -> String {
    UPID.replace("qmstart", "qmshutdown")
}

fn st_upid() -> String {
    UPID.replace("qmstart", "qmstop")
}

fn task_state(f: &FakePve, upid: &str, status: Value) {
    f.on("GET", &format!("/nodes/{NODE}/tasks/{upid}/status"), status);
}

fn task_done() -> Value {
    json!({"status": "stopped", "exitstatus": "OK"})
}

fn task_running() -> Value {
    json!({"status": "running"})
}

fn task_error() -> Value {
    json!({"status": "stopped", "exitstatus": "ERROR: boom"})
}

/// A running VM ready to be stopped, with routes for both power actions.
async fn stop_fixture(
    pool: &sqlx::PgPool,
    f: &FakePve,
    addr: SocketAddr,
    persisted: Option<String>,
) -> (VmCtx, Resource<VmSpec, VmStatus>, VmRow) {
    let ctx = VmCtx::new(pool.clone(), client_for(addr));
    let vmid = 10001u32;
    let (id, _) = seed_vm(pool).await;
    pool_member(f, vmid);
    vm_config(f, vmid);
    vm_status_running(f, vmid);
    f.on(
        "POST",
        &format!("/nodes/{NODE}/qemu/{vmid}/status/shutdown"),
        json!(sd_upid()),
    );
    f.on(
        "POST",
        &format!("/nodes/{NODE}/qemu/{vmid}/status/stop"),
        json!(st_upid()),
    );
    if let Some(u) = &persisted {
        row::set_task_upid(pool, id, Some(u))
            .await
            .expect("persist");
    }
    let row = row::load(&ctx.pool, id).await.expect("load").expect("row");
    let mut r = stopped_resource(id);
    r.status.vmid = vmid;
    r.status.power_state = VmPowerState::Running;
    (ctx, r, row)
}

fn hits(f: &FakePve, what: &str) -> usize {
    f.mutations()
        .iter()
        .filter(|q| q.path.ends_with(what))
        .count()
}

fn is_wait(o: &Outcome) -> bool {
    matches!(o, Outcome::Wait(..))
}

#[tokio::test]
async fn stop_prefers_graceful_shutdown() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let (f, addr) = FakePve::start().await;
    let (ctx, mut r, mut row) = stop_fixture(db.pool(), &f, addr, None).await;
    task_state(&f, &sd_upid(), task_done());
    VmProvider
        .step_stop(&ctx, &mut r, &mut row, now())
        .await
        .expect("stop");
    assert_eq!(r.status.power_state, VmPowerState::Stopped);
    assert_eq!(hits(&f, "/status/shutdown"), 1);
    assert_eq!(hits(&f, "/status/stop"), 0, "no hard stop when ACPI worked");
    // Twice: Proxmox reports stopped, so a skipped step, no new requests.
    let again = VmProvider
        .step_stop(&ctx, &mut r, &mut row, now())
        .await
        .expect("again");
    assert!(matches!(again, Outcome::Progress(s) if s.outcome == StepOutcome::Skipped));
    assert_eq!(f.mutation_count(), 1);
}

#[tokio::test]
async fn failed_shutdown_checkpoints_a_hard_stop_and_returns_without_waiting() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let (f, addr) = FakePve::start().await;
    f.hold_shutdown();
    let (ctx, mut r, mut row) = stop_fixture(db.pool(), &f, addr, None).await;
    task_state(&f, &sd_upid(), task_error());
    task_state(&f, &st_upid(), task_done());
    let out = VmProvider
        .step_stop(&ctx, &mut r, &mut row, now())
        .await
        .expect("stop");
    assert!(is_wait(&out), "the hard stop is awaited by the next call");
    assert_eq!(
        row.status.pve_task_upid.as_deref(),
        Some(st_upid().as_str())
    );
    assert_eq!(hits(&f, "/status/shutdown"), 1);
    assert_eq!(hits(&f, "/status/stop"), 1);
    // Next call: the persisted qmstop finishes and the VM is recorded stopped.
    let out = VmProvider
        .step_stop(&ctx, &mut r, &mut row, now())
        .await
        .expect("resume");
    assert!(matches!(out, Outcome::Progress(_)));
    assert_eq!(r.status.power_state, VmPowerState::Stopped);
    assert!(row.status.pve_task_upid.is_none());
    assert_eq!(f.mutation_count(), 2, "no new requests on resume");
}

#[tokio::test]
async fn timed_out_shutdown_falls_back_to_hard_stop() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let (f, addr) = FakePve::start().await;
    f.hold_shutdown();
    let (ctx, mut r, mut row) = stop_fixture(db.pool(), &f, addr, None).await;
    task_state(&f, &sd_upid(), task_running());
    let out = VmProvider
        .step_stop(&ctx, &mut r, &mut row, now())
        .await
        .expect("stop");
    assert!(is_wait(&out));
    assert_eq!(
        row.status.pve_task_upid.as_deref(),
        Some(st_upid().as_str())
    );
    assert_eq!(hits(&f, "/status/stop"), 1);
}

#[tokio::test]
async fn persisted_shutdown_still_running_falls_back_after_the_wait() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let (f, addr) = FakePve::start().await;
    f.hold_shutdown();
    let (ctx, mut r, mut row) = stop_fixture(db.pool(), &f, addr, Some(sd_upid())).await;
    task_state(&f, &sd_upid(), task_running());
    task_state(&f, &st_upid(), task_done());
    let out = VmProvider
        .step_stop(&ctx, &mut r, &mut row, now())
        .await
        .expect("stop");
    // A timed-out persisted shutdown means hard stop, no second ACPI request.
    assert!(is_wait(&out));
    assert_eq!(hits(&f, "/status/shutdown"), 0);
    assert_eq!(hits(&f, "/status/stop"), 1);
    assert_eq!(
        row.status.pve_task_upid.as_deref(),
        Some(st_upid().as_str())
    );
}

#[tokio::test]
async fn persisted_shutdown_that_succeeded_is_recorded_stopped() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let (f, addr) = FakePve::start().await;
    let (ctx, mut r, mut row) = stop_fixture(db.pool(), &f, addr, Some(sd_upid())).await;
    task_state(&f, &sd_upid(), task_done());
    // The guest is off by now.
    vm_config(&f, 10001);
    let out = VmProvider
        .step_stop(&ctx, &mut r, &mut row, now())
        .await
        .expect("stop");
    assert!(matches!(out, Outcome::Progress(_)));
    assert_eq!(r.status.power_state, VmPowerState::Stopped);
    assert_eq!(f.mutation_count(), 0);
}

#[tokio::test]
async fn persisted_stop_still_running_waits() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let (f, addr) = FakePve::start().await;
    let (ctx, mut r, mut row) = stop_fixture(db.pool(), &f, addr, Some(st_upid())).await;
    task_state(&f, &st_upid(), task_running());
    let out = VmProvider
        .step_stop(&ctx, &mut r, &mut row, now())
        .await
        .expect("stop");
    assert!(is_wait(&out));
    assert_eq!(f.mutation_count(), 0);
    assert_eq!(
        row.status.pve_task_upid.as_deref(),
        Some(st_upid().as_str())
    );
}

#[tokio::test]
async fn failed_stop_task_is_cleared_so_the_retry_reissues_it() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let (f, addr) = FakePve::start().await;
    f.hold_shutdown();
    let (ctx, mut r, mut row) = stop_fixture(db.pool(), &f, addr, Some(st_upid())).await;
    task_state(&f, &st_upid(), task_error());
    let out = VmProvider.step_stop(&ctx, &mut r, &mut row, now()).await;
    assert!(out.is_err());
    assert!(row.status.pve_task_upid.is_none(), "cleared in the row");
    let persisted = row::load(&ctx.pool, r.id.as_uuid())
        .await
        .expect("load")
        .expect("row");
    assert!(
        persisted.status.pve_task_upid.is_none(),
        "cleared in the db"
    );
    // Retry: not stuck on the dead task; the stop is asked for again.
    task_state(&f, &st_upid(), task_done());
    f.on_status(
        "POST",
        &format!("/nodes/{NODE}/qemu/10001/status/shutdown"),
        500,
        json!({"errors": "boom"}),
    );
    let mut row = persisted;
    VmProvider
        .step_stop(&ctx, &mut r, &mut row, now())
        .await
        .expect("retry");
    assert_eq!(hits(&f, "/status/stop"), 1, "reissued");
    assert_eq!(r.status.power_state, VmPowerState::Stopped);
}

#[tokio::test]
async fn shutdown_request_error_falls_back_to_stop() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let (f, addr) = FakePve::start().await;
    let (ctx, mut r, mut row) = stop_fixture(db.pool(), &f, addr, None).await;
    f.on_status(
        "POST",
        &format!("/nodes/{NODE}/qemu/10001/status/shutdown"),
        500,
        json!({"errors": "boom"}),
    );
    task_state(&f, &st_upid(), task_done());
    let out = VmProvider
        .step_stop(&ctx, &mut r, &mut row, now())
        .await
        .expect("stop");
    assert!(matches!(out, Outcome::Progress(_)));
    assert_eq!(r.status.power_state, VmPowerState::Stopped);
    assert_eq!(hits(&f, "/status/stop"), 1);
}

#[tokio::test]
async fn step_power_resumes_a_persisted_shutdown_task() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let (f, addr) = FakePve::start().await;
    let (ctx, mut r, mut row) = stop_fixture(db.pool(), &f, addr, Some(sd_upid())).await;
    r.spec.desired_power = DesiredPower::Running;
    task_state(&f, &sd_upid(), task_done());
    vm_config(&f, 10001);
    let out = VmProvider
        .step_power(&ctx, &mut r, &mut row, now())
        .await
        .expect("power");
    assert!(matches!(out, Outcome::Progress(s) if s.name == "stop"));
    assert_eq!(f.mutation_count(), 0, "resumed, not restarted");
}
