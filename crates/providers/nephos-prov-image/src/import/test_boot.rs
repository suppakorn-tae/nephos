//! Checkpoints project test clones and resumes tests on verified clones.

use nephos_ipam::{VmidPurpose, allocate_vmid_in, release_vmid_in};
use serde_json::Value;

use crate::builds::{TestResult, store::get_build_for_testing};
use crate::download::ImageOps;
use crate::templates::{claim_template_vmid_in, make_build_template};
use crate::testboot::{self, TestBoot, TestBootRequest, VmOps, test_vm_name};

use super::*;

#[derive(sqlx::FromRow)]
struct TestCheckpoint {
    vmid: Option<i32>,
    template: Option<i32>,
    submission_settled: bool,
    distro: String,
    active: bool,
    node: Option<String>,
    storage: Option<String>,
}

pub(super) async fn resume_test_boot(
    pool: &PgPool,
    vms: &dyn VmOps,
    config: &TestBootConfig,
    build: Uuid,
) -> Result<bool, Error> {
    let checkpoint = sqlx::query_as::<_, TestCheckpoint>(
        "select b.import_test_vmid as vmid, b.template_vmid as template,
                b.import_test_started_at < now() - interval '2 minutes' as submission_settled,
                r.distro, p.deleting_at is null as active,
                b.import_download_node as node, b.import_download_storage as storage
         from image_builds b join image_releases r on r.id = b.release_id
         join projects p on p.id = r.project_id
         where b.id = $1 and b.import_test_started_at is not null and b.test_result = 'pending'",
    )
    .bind(build)
    .fetch_optional(pool)
    .await?;
    let Some(TestCheckpoint {
        vmid,
        template,
        submission_settled,
        distro,
        active,
        node,
        storage,
    }) = checkpoint
    else {
        return Ok(false);
    };
    if let Some(vmid) = vmid {
        let template = template.ok_or(testboot::Error::NoTemplate(build))?;
        let template =
            u32::try_from(template).map_err(|_| testboot::Error::BadTemplate(build, template))?;
        let target = u32::try_from(vmid).map_err(|_| testboot::Error::BadVmid(vmid))?;
        let req = TestBootRequest {
            template_vmid: template,
            vmid: target,
            name: test_vm_name(build, target),
            distro,
        };
        let place = (node.as_deref(), storage.as_deref());
        match vms.recover_clone(template, target, &req.name).await {
            Ok(true) if active => {
                let outcome = TestBoot::run_clone(vms, config, &req).await?;
                finish_test(pool, build, vmid, outcome.label, outcome.packages).await?;
                return Ok(true);
            }
            Ok(true) => TestBoot::cleanup(vms, config, &req).await?,
            Ok(false) if !submission_settled => return Err(Error::CleanupPending),
            Ok(false) => {}
            Err(error @ PveError::Locked { .. }) if matches!(&error, PveError::Locked { lock, .. } if lock == "clone") =>
            {
                if !submission_settled
                    || !reclaim_stranded(pool, vms, config, build, place, &req).await?
                {
                    return Err(testboot::Error::from(error).into());
                }
                return Ok(true);
            }
            Err(PveError::Guard(pve_client::GuardViolation::NotOwned { .. })) => {
                if !submission_settled {
                    return Err(Error::CleanupPending);
                }
                if reclaim_stranded(pool, vms, config, build, place, &req).await? {
                    return Ok(true);
                }
            }
            Err(error) => return Err(testboot::Error::from(error).into()),
        }
        reap_disks(vms, config, place, target).await?;
        finish_test(pool, build, vmid, TestResult::Failed, None).await?;
    }
    Err(Error::InterruptedTestBoot)
}

async fn reclaim_stranded(
    pool: &PgPool,
    vms: &dyn VmOps,
    config: &TestBootConfig,
    build: Uuid,
    place: (Option<&str>, Option<&str>),
    req: &TestBootRequest,
) -> Result<bool, Error> {
    let vmid = i32::try_from(req.vmid).map_err(|_| testboot::Error::BadVmid(-1))?;
    let mut tx = pool.begin().await?;
    let reserved: Option<bool> = sqlx::query_scalar(
        "select true from image_builds b join vmids v on v.vmid = b.import_test_vmid
         where b.id = $1 and b.import_test_vmid = $2 and b.template_vmid = $3
           and b.test_result = 'pending' and v.purpose = 'vm'
         for update of b, v",
    )
    .bind(build)
    .bind(vmid)
    .bind(i32::try_from(req.template_vmid).map_err(|_| testboot::Error::BadVmid(vmid))?)
    .fetch_optional(&mut *tx)
    .await?;
    if reserved != Some(true) {
        return Err(Error::CleanupPending);
    }
    let reclaimed = vms
        .reclaim_stranded_clone(req, config.task_timeout)
        .await
        .map_err(testboot::Error::from)?;
    if reclaimed {
        reap_disks(vms, config, place, req.vmid).await?;
        finish_test_in(&mut tx, build, vmid, TestResult::Failed, None).await?;
    }
    tx.commit().await?;
    Ok(reclaimed)
}

/// Free every disk the reserved VMID still holds on the checkpointed node and storage.
/// A reservation is released only once none is left, even when the guest is already gone.
async fn reap_disks(
    vms: &dyn VmOps,
    config: &TestBootConfig,
    (node, storage): (Option<&str>, Option<&str>),
    vmid: u32,
) -> Result<(), Error> {
    let (Some(node), Some(storage)) = (node, storage) else {
        return Err(Error::CleanupPending);
    };
    for _ in 0..8 {
        let Some(task) = vms
            .free_clone_disk(node, storage, vmid)
            .await
            .map_err(testboot::Error::from)?
        else {
            return Ok(());
        };
        vms.wait_task(&task, config.task_timeout)
            .await
            .map_err(testboot::Error::from)?;
    }
    Err(Error::CleanupPending)
}

pub(super) async fn test_template(
    pool: &PgPool,
    images: &dyn ImageOps,
    vms: &dyn VmOps,
    shared: &SharedStorage,
    config: TestBootConfig,
    build: Uuid,
) -> Result<(), Error> {
    let mut tx = pool.begin().await?;
    if lock_import_project(&mut tx, build).await? {
        claim_template_vmid_in(&mut tx, build, shared.vmid_min).await?;
    } else {
        // An interrupted create can still be running after the project starts
        // deleting. Finish reconciliation for its existing reservation.
        let started: bool = sqlx::query_scalar(
            "select template_vmid is not null from image_builds where id = $1 and test_result = 'pending'",
        )
        .bind(build)
        .fetch_optional(&mut *tx)
        .await?
        .unwrap_or(false);
        if !started {
            return Err(Error::BuildSettled);
        }
    }
    tx.commit().await?;
    make_build_template(pool, images, shared, build).await?;
    boot_template(pool, vms, config, build).await
}

pub(super) async fn boot_template(
    pool: &PgPool,
    vms: &dyn VmOps,
    config: TestBootConfig,
    build: Uuid,
) -> Result<(), Error> {
    let row = get_build_for_testing(pool, build)
        .await
        .map_err(testboot::Error::from)?;
    let template = row
        .template_vmid
        .ok_or(testboot::Error::NoTemplate(build))?;
    let template_vmid =
        u32::try_from(template).map_err(|_| testboot::Error::BadTemplate(build, template))?;

    let mut tx = pool.begin().await?;
    if !lock_import_project(&mut tx, build).await? {
        return Err(Error::BuildSettled);
    }
    let allocated = allocate_vmid_in(&mut tx, VmidPurpose::Vm, config.vmid_min).await?;
    let vmid = u32::try_from(allocated).map_err(|_| testboot::Error::BadVmid(allocated))?;
    let checkpoint = sqlx::query(
        "update image_builds set import_test_started_at = now(), import_test_vmid = $2
         where id = $1 and import_test_started_at is null and test_result = 'pending'",
    )
    .bind(build)
    .bind(allocated)
    .execute(&mut *tx)
    .await?;
    if checkpoint.rows_affected() == 0 {
        tx.rollback().await?;
        return Err(Error::InterruptedTestBoot);
    }
    tx.commit().await?;

    let req = TestBootRequest {
        template_vmid,
        vmid,
        name: test_vm_name(build, vmid),
        distro: row.distro,
    };
    match TestBoot::run_steps(vms, &config, &req).await {
        Ok(outcome) => finish_test(pool, build, allocated, outcome.label, outcome.packages).await,
        Err(testboot::Error::Pve(PveError::Guard(pve_client::GuardViolation::NotOwned {
            ..
        }))) => finish_test(pool, build, allocated, TestResult::Failed, None).await,
        Err(testboot::Error::ClonePaused(_)) => {
            // The quorum check refused the original clone request before
            // submission. Clear its unused reservation so the boot can retry.
            let mut tx = pool.begin().await?;
            let reset = sqlx::query(
                "update image_builds set import_test_started_at = null, import_test_vmid = null
                 where id = $1 and import_test_vmid = $2 and test_result = 'pending'",
            )
            .bind(build)
            .bind(allocated)
            .execute(&mut *tx)
            .await?;
            if reset.rows_affected() == 1 {
                release_vmid_in(&mut tx, allocated).await?;
            }
            tx.commit().await?;
            Err(Error::ReadOnly)
        }
        Err(error) => Err(error.into()),
    }
}

async fn finish_test(
    pool: &PgPool,
    build: Uuid,
    vmid: i32,
    label: TestResult,
    packages: Option<Value>,
) -> Result<(), Error> {
    let mut tx = pool.begin().await?;
    finish_test_in(&mut tx, build, vmid, label, packages).await?;
    tx.commit().await?;
    Ok(())
}

async fn finish_test_in(
    conn: &mut PgConnection,
    build: Uuid,
    vmid: i32,
    label: TestResult,
    packages: Option<Value>,
) -> Result<(), Error> {
    let result = sqlx::query(
        "update image_builds set test_result = $3, tested_at = now(),
                packages = $4, import_test_vmid = null
         where id = $1 and import_test_vmid = $2",
    )
    .bind(build)
    .bind(vmid)
    .bind(label)
    .bind(packages)
    .execute(&mut *conn)
    .await?;
    if result.rows_affected() == 1 {
        release_vmid_in(conn, vmid).await?;
    }
    Ok(())
}
