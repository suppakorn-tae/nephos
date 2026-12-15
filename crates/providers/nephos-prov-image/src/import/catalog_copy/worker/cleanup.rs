//! Reclaims an interrupted catalog copy while holding its VMID reservation.

use std::time::Duration;

use nephos_ipam::release_vmid_in;
use pve_client::{Error as PveError, GuardViolation, PveClient};
use sqlx::{PgConnection, PgPool, types::Json};
use time::OffsetDateTime;
use uuid::Uuid;

use super::{Attempt, RECOVERY_WINDOW};
use crate::import::{Error, TASK_TIMEOUT};
use crate::templates::to_vmid;

pub(super) async fn cleanup(
    pool: &PgPool,
    pve: &PveClient,
    build: Uuid,
    name: &str,
    attempt: &Attempt,
) -> Result<(), Error> {
    let target = to_vmid(attempt.target)?;
    let mut tx = pool.begin().await?;
    // Keep the exact build, checkpoint and IPAM row valid across the remote
    // writes and release them together only once the target is empty.
    let verified: Option<bool> = sqlx::query_scalar(
        "select true from image_builds b join vmids v on v.vmid = b.template_vmid
         where b.id = $1 and b.template_vmid = $2 and b.test_result = 'pending'
           and v.purpose = 'template' and b.catalog_copy['attempt'] = $3
         for update of b, v",
    )
    .bind(build)
    .bind(attempt.target)
    .bind(Json(attempt))
    .fetch_optional(&mut *tx)
    .await?;
    if verified != Some(true) {
        return Err(PveError::from(GuardViolation::NotOwned {
            kind: "catalog clone",
            id: target.to_string(),
            why: "the attempt does not match the build's VMID reservation".into(),
        })
        .into());
    }

    match attempt.task(pve, target).await? {
        Some(task) => match pve.task_status(&task).await {
            Ok(status) if status.status == "stopped" => {}
            Ok(_) => return Err(Error::CopyPending),
            Err(PveError::TaskMissing { .. }) => {}
            Err(error) => return Err(error.into()),
        },
        None if OffsetDateTime::now_utc() - attempt.submitted_at < RECOVERY_WINDOW => {
            return Err(Error::CopyPending);
        }
        None => {}
    }
    for vmid in [attempt.source_vmid, target] {
        if pve
            .node_has_active_vm_mutations(&attempt.node, vmid)
            .await?
        {
            return Err(Error::CopyPending);
        }
    }
    if let Some(task) = pve
        .delete_reserved_catalog_clone(
            &attempt.node,
            &attempt.storage,
            attempt.source_vmid,
            target,
            name,
        )
        .await?
    {
        pve.wait_task(&task, TASK_TIMEOUT).await?;
    }
    while let Some(task) = pve
        .free_snapshot_clone_disk(&attempt.node, &attempt.storage, target)
        .await?
    {
        pve.wait_task(&task, Duration::from_secs(60)).await?;
    }
    finish_failure(&mut tx, build).await?;
    tx.commit().await?;
    Ok(())
}

pub(super) async fn fail(pool: &PgPool, build: Uuid) -> Result<(), Error> {
    let mut tx = pool.begin().await?;
    finish_failure(&mut tx, build).await?;
    tx.commit().await?;
    Ok(())
}

/// Fail a build whose destination only an operator can remove. The template
/// VMID, its `vmids` row and the attempt stay, so the VMID is never reused while
/// the stranded guest may still occupy it; a later run finds the build settled.
pub(super) async fn require_operator(pool: &PgPool, build: Uuid) -> Result<(), Error> {
    sqlx::query(
        "update image_builds set test_result = 'failed', tested_at = now()
         where id = $1 and test_result = 'pending'",
    )
    .bind(build)
    .execute(pool)
    .await?;
    Ok(())
}

async fn finish_failure(conn: &mut PgConnection, build: Uuid) -> Result<(), Error> {
    let released: Option<Option<i32>> = sqlx::query_scalar(
        "update image_builds set test_result = 'failed', tested_at = now(),
            template_vmid = null, catalog_copy = catalog_copy - 'attempt'
         where id = $1 and test_result = 'pending' returning old.template_vmid",
    )
    .bind(build)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some(target) = released.flatten() {
        release_vmid_in(conn, target).await?;
    }
    Ok(())
}
