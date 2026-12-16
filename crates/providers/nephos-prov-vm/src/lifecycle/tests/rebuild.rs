//! Tests for the OS-disk rebuild (IMG-12): the steps, their retry safety and
//! the failure paths, against a stateful fake Proxmox and a real database.

use super::rebuild_fake::{DATA_DISK, OLD_DISK, Pve, TEMPLATE_DISK};
use super::*;
use nephos_core::condition::{Condition, ConditionStatus, ConditionType};

struct Env {
    _test: TestDatabase,
    db: Database,
    pve: Pve,
    ctx: VmCtx,
    id: Uuid,
    build: Uuid,
    r: Resource<VmSpec, VmStatus>,
}

/// What a run of the rebuild did.
struct Run {
    /// The steps that finished, in order.
    steps: Vec<&'static str>,
    /// How the run ended: `None` when the rebuild finished.
    stopped: Option<Outcome>,
}

/// A Virtual Machine with a requested rebuild from a second build whose
/// template disk is `template_gib` GiB; the VM is `power` and wants that.
async fn env(power: &'static str, template_gib: u64) -> Option<Env> {
    let (test, db) = test_db().await?;
    let pool = db.pool();
    let (id, _) = seed_vm(pool).await;
    let (pve, addr) = Pve::start(power, template_gib).await;
    let ctx = VmCtx::new(pool.clone(), client_for(addr));
    sqlx::query("insert into vmids (vmid, purpose) values (19001, 'template')")
        .execute(pool)
        .await
        .unwrap();
    let build: Uuid = sqlx::query_scalar(
        "insert into image_builds (id, release_id, serial, reason, test_result, nas_volid, template_vmid) \
         select $1, release_id, '2', 'manual', 'full', 'nas:import/u2.qcow2', 19001 \
         from image_builds limit 1 returning id",
    )
    .bind(Uuid::now_v7())
    .fetch_one(pool)
    .await
    .unwrap();
    let desired = if power == "running" {
        "running"
    } else {
        "stopped"
    };
    sqlx::query(
        "update virtual_machines set rebuild_build_id = $2, rebuild_requested_at = now(), \
         image_build_id = $2, power_state = $3::vm_power_state, desired_power = $4 where id = $1",
    )
    .bind(id)
    .bind(build)
    .bind(power)
    .bind(desired)
    .execute(pool)
    .await
    .unwrap();
    let mut r = stopped_resource(id);
    for ty in [ConditionType::Cloned, ConditionType::Ready] {
        r.set_condition(Condition::new(ty, ConditionStatus::True, 1, now()));
    }
    Some(Env {
        _test: test,
        db,
        pve,
        ctx,
        id,
        build,
        r,
    })
}

impl Env {
    fn pool(&self) -> &sqlx::PgPool {
        self.db.pool()
    }

    async fn row(&self) -> VmRow {
        row::load(self.pool(), self.id).await.unwrap().unwrap()
    }

    /// Drives the rebuild like the engine does: one call per reconcile, the
    /// row read afresh each time.
    async fn run(&mut self) -> Run {
        let mut steps = Vec::new();
        for _ in 0..30 {
            let mut row = self.row().await;
            self.r.spec = row.spec.clone();
            self.r.status = row.status.clone();
            match VmProvider
                .rebuild_gate(&self.ctx, &mut self.r, &mut row, now())
                .await
                .expect("rebuild gate")
            {
                None => {
                    return Run {
                        steps,
                        stopped: None,
                    };
                }
                Some(Outcome::Progress(step)) => steps.push(step.name),
                Some(other) => {
                    return Run {
                        steps,
                        stopped: Some(other),
                    };
                }
            }
        }
        panic!("the rebuild did not finish: {steps:?}");
    }

    /// What a crash leaves in the database: the checkpoints.
    async fn checkpoint(&self, step: Option<&str>, old: Option<&str>) {
        sqlx::query(
            "update virtual_machines set rebuild_step = $2, rebuild_old_volid = $3 where id = $1",
        )
        .bind(self.id)
        .bind(step)
        .bind(old)
        .execute(self.pool())
        .await
        .unwrap();
    }

    async fn rebuild_columns(&self) -> (Option<Uuid>, bool, Option<String>, Option<String>) {
        sqlx::query_as(
            "select rebuild_build_id, rebuild_requested_at is not null, rebuild_old_volid, rebuild_step \
             from virtual_machines where id = $1",
        )
        .bind(self.id)
        .fetch_one(self.pool())
        .await
        .unwrap()
    }
}

fn imports(pve: &Pve) -> usize {
    pve.config_writes("scsi0")
        .iter()
        .filter(|c| c.get("scsi0").is_some_and(|v| v.contains("import-from=")))
        .count()
}

fn deletes(pve: &Pve) -> Vec<String> {
    pve.config_writes("delete")
        .iter()
        .filter_map(|c| c.get("delete").map(str::to_owned))
        .collect()
}

#[tokio::test]
async fn a_full_rebuild_swaps_the_boot_disk_and_frees_only_the_old_one() {
    let Some(mut env) = env("running", 3).await else {
        return;
    };
    let before = env.row().await;
    let run = env.run().await;
    assert!(run.stopped.is_none(), "{:?}", run.stopped);
    assert_eq!(
        run.steps,
        ["stopping", "swapping", "resizing", "cleanup", "cloud-init"]
    );
    // The new boot disk is a fresh copy of the template, grown to the spec.
    let boot = env.pve.config_str("scsi0").unwrap();
    assert!(boot.starts_with("local-lvm:vm-10001-disk-1,"), "{boot}");
    assert_eq!(env.pve.size_gib("local-lvm:vm-10001-disk-1"), Some(20));
    // Only the old OS disk was freed; data volumes and the template stay.
    let mut volumes = env.pve.volumes();
    volumes.sort();
    let mut expected = [DATA_DISK, TEMPLATE_DISK, "local-lvm:vm-10001-disk-1"];
    expected.sort();
    assert_eq!(volumes, expected);
    assert_eq!(
        env.pve.config_str("scsi1").unwrap(),
        format!("{DATA_DISK},size=5G")
    );
    assert_eq!(imports(&env.pve), 1);
    assert_eq!(deletes(&env.pve), ["unused0"]);
    assert!(env.pve.config().keys().all(|k| !k.starts_with("unused")));
    // The guest was stopped, its cloud-init drive written again, then started.
    assert_eq!(env.pve.power(), "running");
    assert_eq!(env.pve.instance_ids(), ["instance-1"]);
    let after = env.row().await;
    assert_eq!(after.status.mac_address, before.status.mac_address);
    assert_eq!(after.status.private_ip, before.status.private_ip);
    assert_eq!(after.status.vmid, before.status.vmid);
    assert_eq!(after.spec.image_build_id, Some(env.build));
    assert_eq!(env.rebuild_columns().await, (None, false, None, None));
    let logged: Vec<(String, serde_json::Value)> =
        sqlx::query_as("select action, detail from audit_log where target_id = $1")
            .bind(env.id)
            .fetch_all(env.pool())
            .await
            .unwrap();
    assert_eq!(logged.len(), 1);
    assert_eq!(logged[0].0, "vm.rebuilt");
    assert_eq!(logged[0].1["message"], "rebuilt from build 2");
}

#[tokio::test]
async fn a_crash_after_recording_the_old_disk_imports_once() {
    let Some(mut env) = env("stopped", 3).await else {
        return;
    };
    env.checkpoint(Some("swapping"), Some(OLD_DISK)).await;
    let run = env.run().await;
    assert!(run.stopped.is_none(), "{:?}", run.stopped);
    assert_eq!(imports(&env.pve), 1);
    assert!(
        env.pve
            .config_str("scsi0")
            .unwrap()
            .starts_with("local-lvm:vm-10001-disk-1,")
    );
    assert!(!env.pve.volumes().contains(&OLD_DISK.to_owned()));
}

#[tokio::test]
async fn the_old_disk_is_recorded_once_and_before_the_import() {
    let Some(mut env) = env("stopped", 3).await else {
        return;
    };
    env.checkpoint(Some("swapping"), None).await;
    // The import fails after the old disk was recorded.
    env.pve.fail_once(Method::PUT, "/config", "scsi0");
    let run = env.run().await;
    assert!(matches!(run.stopped, Some(Outcome::Failed(_))));
    assert_eq!(env.rebuild_columns().await.2.as_deref(), Some(OLD_DISK));
    // A retry never overwrites the record, even though the live disk differs.
    env.pve.crash_after_import();
    let run = env.run().await;
    assert!(run.stopped.is_none(), "{:?}", run.stopped);
    assert_eq!(env.pve.volumes().len(), 3);
}

#[tokio::test]
async fn a_crash_after_the_import_does_not_import_again() {
    let Some(mut env) = env("stopped", 3).await else {
        return;
    };
    env.pve.crash_after_import();
    env.checkpoint(Some("swapping"), Some(OLD_DISK)).await;
    let run = env.run().await;
    assert!(run.stopped.is_none(), "{:?}", run.stopped);
    assert_eq!(imports(&env.pve), 0, "no second import");
    assert_eq!(deletes(&env.pve), ["unused0"]);
    assert_eq!(env.pve.size_gib("local-lvm:vm-10001-disk-1"), Some(20));
}

#[tokio::test]
async fn a_crash_mid_cleanup_never_deletes_twice_or_another_volume() {
    let Some(mut env) = env("stopped", 3).await else {
        return;
    };
    // The old disk is already gone; another unused disk and the data stay.
    env.pve.crash_after_import();
    env.pve.forget_old_disk();
    env.pve.add_unused("unused1", "local-lvm:vm-10001-disk-9");
    env.checkpoint(Some("cleanup"), Some(OLD_DISK)).await;
    let run = env.run().await;
    assert!(run.stopped.is_none(), "{:?}", run.stopped);
    assert!(
        deletes(&env.pve).is_empty(),
        "nothing is left to delete: {:?}",
        env.pve.writes()
    );
    assert!(env.pve.config().contains_key("unused1"));
    let volumes = env.pve.volumes();
    assert!(volumes.contains(&"local-lvm:vm-10001-disk-9".to_owned()));
    assert!(volumes.contains(&DATA_DISK.to_owned()));
}

/// The writes that stopped the VM (`POST .../status/shutdown|stop`).
fn stops(pve: &Pve) -> usize {
    pve.writes()
        .iter()
        .filter(|c| c.path.ends_with("/status/shutdown") || c.path.ends_with("/status/stop"))
        .count()
}

#[tokio::test]
async fn a_vm_started_after_swapping_is_stopped_again_and_cleanup_finishes() {
    let Some(mut env) = env("running", 3).await else {
        return;
    };
    // Swapped and recorded, then the VM was started before `cleanup`.
    env.pve.crash_after_import();
    env.pve.start_vm();
    env.checkpoint(Some("cleanup"), Some(OLD_DISK)).await;
    let run = env.run().await;
    assert!(run.stopped.is_none(), "{:?}", run.stopped);
    assert_eq!(stops(&env.pve), 1);
    assert_eq!(deletes(&env.pve), ["unused0"]);
    let volumes = env.pve.volumes();
    assert!(!volumes.contains(&OLD_DISK.to_owned()));
    assert!(volumes.contains(&DATA_DISK.to_owned()));
    assert!(volumes.contains(&TEMPLATE_DISK.to_owned()));
    assert_eq!(imports(&env.pve), 0);
    // It went on from `cleanup`; the VM runs again at the end.
    assert_eq!(run.steps, ["cleanup", "cloud-init"]);
    assert_eq!(env.pve.power(), "running");
    assert_eq!(env.rebuild_columns().await, (None, false, None, None));
}

#[tokio::test]
async fn a_vm_started_before_the_import_is_stopped_again_and_imported_once() {
    let Some(mut env) = env("running", 3).await else {
        return;
    };
    env.checkpoint(Some("swapping"), Some(OLD_DISK)).await;
    let run = env.run().await;
    assert!(run.stopped.is_none(), "{:?}", run.stopped);
    // The VM runs while `swapping` is due: the one stop is the retry's.
    assert_eq!(stops(&env.pve), 1);
    assert_eq!(imports(&env.pve), 1);
    assert_eq!(deletes(&env.pve), ["unused0"]);
    assert_eq!(env.rebuild_columns().await, (None, false, None, None));
}

#[tokio::test]
async fn cleanup_deletes_only_the_recorded_unused_entry() {
    let Some(mut env) = env("stopped", 3).await else {
        return;
    };
    env.pve.crash_after_import();
    env.pve.add_unused("unused1", "local-lvm:vm-10001-disk-9");
    env.checkpoint(Some("cleanup"), Some(OLD_DISK)).await;
    let run = env.run().await;
    assert!(run.stopped.is_none(), "{:?}", run.stopped);
    assert_eq!(deletes(&env.pve), ["unused0"]);
    assert_eq!(
        env.pve.config_str("unused1").as_deref(),
        Some("local-lvm:vm-10001-disk-9")
    );
    assert!(
        env.pve
            .volumes()
            .contains(&"local-lvm:vm-10001-disk-9".to_owned())
    );
    assert!(env.pve.volumes().contains(&DATA_DISK.to_owned()));
}

#[tokio::test]
async fn a_stopped_vm_stays_stopped() {
    let Some(mut env) = env("stopped", 3).await else {
        return;
    };
    let run = env.run().await;
    assert!(run.stopped.is_none(), "{:?}", run.stopped);
    assert_eq!(env.pve.power(), "stopped");
    assert!(
        env.pve
            .writes()
            .iter()
            .all(|c| !c.path.contains("/status/")),
        "no power call at all"
    );
    assert_eq!(env.pve.instance_ids().len(), 1);
}

#[tokio::test]
async fn a_missing_template_fails_before_anything_changes() {
    let Some(mut env) = env("running", 3).await else {
        return;
    };
    env.pve.remove_template();
    let run = env.run().await;
    let Some(Outcome::Failed(error)) = run.stopped else {
        panic!("expected a failure: {:?}", run.stopped);
    };
    assert!(error.reason.contains("no template"), "{}", error.reason);
    assert!(env.pve.writes().is_empty(), "nothing was changed");
    assert_eq!(env.pve.power(), "running");
    let (build, _, old, step) = env.rebuild_columns().await;
    assert_eq!((build, old, step), (Some(env.build), None, None));
}

#[tokio::test]
async fn a_vm_with_snapshots_fails_before_anything_changes() {
    let Some(mut env) = env("running", 3).await else {
        return;
    };
    env.pve.add_snapshot("before-upgrade");
    let run = env.run().await;
    let Some(Outcome::Failed(error)) = run.stopped else {
        panic!("expected a failure: {:?}", run.stopped);
    };
    assert_eq!(error.reason, "delete the VM's snapshots before a rebuild");
    assert!(run.steps.is_empty());
    assert!(env.pve.writes().is_empty(), "nothing was changed");
    assert_eq!(env.pve.power(), "running");
    let (build, _, old, step) = env.rebuild_columns().await;
    assert_eq!((build, old, step), (Some(env.build), None, None));
}

#[tokio::test]
async fn a_template_disk_larger_than_the_boot_disk_fails_before_anything_changes() {
    let Some(mut env) = env("running", 30).await else {
        return;
    };
    let run = env.run().await;
    assert!(matches!(run.stopped, Some(Outcome::Failed(_))));
    assert!(env.pve.writes().is_empty());
}

#[tokio::test]
async fn a_proxmox_error_fails_the_vm_and_a_retry_resumes_at_the_same_step() {
    let Some(mut env) = env("running", 3).await else {
        return;
    };
    env.pve.fail_once(Method::PUT, "/config", "scsi0");
    let run = env.run().await;
    assert_eq!(run.steps, ["stopping"]);
    let Some(Outcome::Failed(error)) = run.stopped else {
        panic!("expected a failure: {:?}", run.stopped);
    };
    assert!(error.reason.contains("Proxmox refused"), "{}", error.reason);
    // The columns stay, at the step that failed; the old disk is still there.
    let (build, requested, old, step) = env.rebuild_columns().await;
    assert_eq!((build, requested), (Some(env.build), true));
    assert_eq!(old.as_deref(), Some(OLD_DISK));
    assert_eq!(step.as_deref(), Some("swapping"));
    assert!(env.pve.volumes().contains(&OLD_DISK.to_owned()));
    // The address of the live VM is not released by the failure.
    assert!(env.row().await.status.private_ip.is_some());
    let run = env.run().await;
    assert!(run.stopped.is_none(), "{:?}", run.stopped);
    assert_eq!(run.steps.first(), Some(&"swapping"));
    assert_eq!(env.rebuild_columns().await, (None, false, None, None));
    assert_eq!(env.pve.power(), "running");
}

#[tokio::test]
async fn a_locked_vm_waits_without_touching_anything() {
    let Some(mut env) = env("running", 3).await else {
        return;
    };
    env.pve.set_lock(Some("snapshot"));
    let run = env.run().await;
    assert!(matches!(run.stopped, Some(Outcome::Wait(..))));
    assert!(env.pve.writes().is_empty());
    env.pve.set_lock(None);
    assert!(env.run().await.stopped.is_none());
}

#[tokio::test]
async fn a_vm_that_was_never_created_drops_the_request() {
    let Some(env) = env("stopped", 3).await else {
        return;
    };
    sqlx::query("update virtual_machines set host_id = null where id = $1")
        .bind(env.id)
        .execute(env.pool())
        .await
        .unwrap();
    let mut r = stopped_resource(env.id);
    let mut row = env.row().await;
    let outcome = VmProvider
        .rebuild_gate(&env.ctx, &mut r, &mut row, now())
        .await
        .unwrap();
    assert!(outcome.is_none());
    assert_eq!(env.rebuild_columns().await, (None, false, None, None));
    assert!(env.pve.calls().is_empty());
    // The create path uses the new build, which the API already set.
    assert_eq!(env.row().await.spec.image_build_id, Some(env.build));
}

#[tokio::test]
async fn a_clone_still_running_keeps_the_request_for_later() {
    let Some(env) = env("stopped", 3).await else {
        return;
    };
    sqlx::query("update virtual_machines set pve_task_upid = 'UPID:node-1:1:1:1:qmclone:10001:u@pve!t:' where id = $1")
        .bind(env.id)
        .execute(env.pool())
        .await
        .unwrap();
    let mut r = stopped_resource(env.id);
    let mut row = env.row().await;
    let outcome = VmProvider
        .rebuild_gate(&env.ctx, &mut r, &mut row, now())
        .await
        .unwrap();
    assert!(outcome.is_none());
    assert_eq!(env.rebuild_columns().await.0, Some(env.build));
}

#[tokio::test]
async fn the_reconcile_runs_the_rebuild_before_its_normal_steps() {
    let Some(mut env) = env("running", 3).await else {
        return;
    };
    // A lock makes the whole reconcile wait: no normal step ran first.
    env.pve.set_lock(Some("backup"));
    let outcome = VmProvider
        .reconcile_inner(&env.ctx, &mut env.r)
        .await
        .unwrap();
    assert!(matches!(outcome, Outcome::Wait(..)), "{outcome:?}");
    assert!(env.pve.writes().is_empty());
    env.pve.set_lock(None);
    // A failure fails the VM without the create cleanup: the address stays.
    env.pve.remove_template();
    let outcome = VmProvider
        .reconcile_inner(&env.ctx, &mut env.r)
        .await
        .unwrap();
    assert!(matches!(outcome, Outcome::Failed(_)), "{outcome:?}");
    assert!(env.row().await.status.private_ip.is_some());
    assert_eq!(env.rebuild_columns().await.0, Some(env.build));
}
