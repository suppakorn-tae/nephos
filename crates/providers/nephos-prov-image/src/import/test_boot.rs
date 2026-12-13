//! Checkpoints project test clones and cleans up interrupted tests without rebooting.

use nephos_ipam::{VmidPurpose, allocate_vmid_in, release_vmid_in};
use serde_json::Value;

use crate::builds::{TestResult, store::get_build_for_testing};
use crate::templates::make_build_template;
use crate::testboot::{self, TestBoot, TestBootRequest, VmOps, test_vm_name};

use super::*;

pub(super) async fn resume_test_boot(
    pool: &PgPool,
    vms: &dyn VmOps,
    config: &TestBootConfig,
    build: Uuid,
) -> Result<(), Error> {
    let checkpoint: Option<(Option<i32>, Option<i32>, bool)> = sqlx::query_as(
        "select import_test_vmid, template_vmid,
                import_test_started_at < now() - interval '2 minutes'
         from image_builds
         where id = $1 and import_test_started_at is not null and test_result = 'pending'",
    )
    .bind(build)
    .fetch_optional(pool)
    .await?;
    let Some((vmid, template, submission_settled)) = checkpoint else {
        return Ok(());
    };
    if let Some(vmid) = vmid {
        let template = template.ok_or(testboot::Error::NoTemplate(build))?;
        let template =
            u32::try_from(template).map_err(|_| testboot::Error::BadTemplate(build, template))?;
        let target = u32::try_from(vmid).map_err(|_| testboot::Error::BadVmid(vmid))?;
        if vms
            .recover_clone(template, target)
            .await
            .map_err(testboot::Error::from)?
        {
            TestBoot::cleanup(vms, config, target).await?;
        } else if !submission_settled {
            // A lost clone response can precede Proxmox publishing its task.
            return Err(Error::CleanupPending);
        }
        finish_test(pool, build, vmid, TestResult::Failed, None).await?;
    }
    Err(Error::InterruptedTestBoot)
}

pub(super) async fn test_template(
    pool: &PgPool,
    images: &dyn ImageOps,
    vms: &dyn VmOps,
    shared: &SharedStorage,
    config: TestBootConfig,
    build: Uuid,
) -> Result<(), Error> {
    make_build_template(pool, images, shared, build).await?;
    let row = get_build_for_testing(pool, build)
        .await
        .map_err(testboot::Error::from)?;
    let template = row
        .template_vmid
        .ok_or(testboot::Error::NoTemplate(build))?;
    let template_vmid =
        u32::try_from(template).map_err(|_| testboot::Error::BadTemplate(build, template))?;

    let mut tx = pool.begin().await?;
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
        name: test_vm_name(vmid),
        distro: row.distro,
    };
    let outcome = TestBoot::run_steps(vms, &config, &req).await?;
    finish_test(pool, build, allocated, outcome.label, outcome.packages).await
}

async fn finish_test(
    pool: &PgPool,
    build: Uuid,
    vmid: i32,
    label: TestResult,
    packages: Option<Value>,
) -> Result<(), Error> {
    let mut tx = pool.begin().await?;
    let result = sqlx::query(
        "update image_builds set test_result = $3, tested_at = now(),
                packages = $4, import_test_vmid = null
         where id = $1 and import_test_vmid = $2",
    )
    .bind(build)
    .bind(vmid)
    .bind(label)
    .bind(packages)
    .execute(&mut *tx)
    .await?;
    if result.rows_affected() == 1 {
        release_vmid_in(&mut tx, vmid).await?;
    }
    tx.commit().await?;
    Ok(())
}
