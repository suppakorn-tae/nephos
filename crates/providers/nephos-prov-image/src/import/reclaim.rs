//! Reclaims the template, source volume and VMID of a settled project image once its project is deleting.

#[cfg(test)]
mod tests;

use std::time::Duration;

use nephos_ipam::release_vmid_in;
use pve_client::Error as PveError;
use sqlx::PgPool;
use uuid::Uuid;

use super::{Error, ImportWorker, TASK_TIMEOUT};
use crate::download::{ImageOps, PveImageOps};
use crate::templates::to_vmid;

#[derive(sqlx::FromRow)]
struct Settled {
    template_vmid: Option<i32>,
    nas_volid: Option<String>,
    node: Option<String>,
}

impl ImportWorker {
    pub(super) async fn reclaim_project_build(
        &self,
        pool: &PgPool,
        build: Uuid,
    ) -> Result<bool, Error> {
        let ops = PveImageOps::new(self.pve.clone());
        reclaim_project_build(pool, &ops, build, TASK_TIMEOUT).await
    }
}

/// Removes the Proxmox template, the source volume and the VMID reservation of a
/// settled build that belongs to a deleting project, in that order, so a retry after
/// a crash finds the rest still to do (ARC-03). The build row keeps its references
/// until everything is gone, which is what holds the project's teardown back.
///
/// Returns `false` when the build is not one this reclaims: a shared catalog
/// build, a build of a live project, one still pending, or one that holds a
/// test-clone reservation (an operator settles that). A failed or unknown
/// Proxmox outcome is an error and leaves the build as it was, so the next run
/// repeats it.
pub async fn reclaim_project_build(
    pool: &PgPool,
    ops: &dyn ImageOps,
    build: Uuid,
    task_timeout: Duration,
) -> Result<bool, Error> {
    // A failed saved image is reaped with its clone and source snapshot instead.
    let Some(row) = sqlx::query_as::<_, Settled>(
        "select b.template_vmid, b.nas_volid, b.import_download_node as node
         from image_builds b join image_releases r on r.id = b.release_id
         join projects p on p.id = r.project_id
         where b.id = $1 and p.deleting_at is not null and b.import_test_vmid is null
           and (b.test_result in ('full', 'basic')
                or (b.test_result = 'failed' and b.reason <> 'saved_vm'))
           and (b.template_vmid is not null or b.nas_volid is not null)",
    )
    .bind(build)
    .fetch_optional(pool)
    .await?
    else {
        return Ok(false);
    };
    if let Some(vmid) = row.template_vmid {
        let task = ops.delete_vm(to_vmid(vmid)?).await.map_err(pve)?;
        wait(ops, task, task_timeout).await?;
    }
    if let Some(volid) = &row.nas_volid {
        // The storage is the volume's own prefix and the node was pinned with it;
        // without either the volume cannot be removed safely, so keep waiting.
        let (Some((storage, _)), Some(node)) = (volid.split_once(':'), row.node.as_deref()) else {
            return Err(Error::CleanupPending);
        };
        let task = ops.delete_volume(node, storage, volid).await.map_err(pve)?;
        wait(ops, task, task_timeout).await?;
    }
    let mut tx = pool.begin().await?;
    let cleared = sqlx::query(
        "update image_builds set template_vmid = null, nas_volid = null,
                removed_at = coalesce(removed_at, now())
         where id = $1 and template_vmid is not distinct from $2
           and nas_volid is not distinct from $3",
    )
    .bind(build)
    .bind(row.template_vmid)
    .bind(&row.nas_volid)
    .execute(&mut *tx)
    .await?;
    if cleared.rows_affected() == 1
        && let Some(vmid) = row.template_vmid
    {
        release_vmid_in(&mut tx, vmid).await?;
    }
    tx.commit().await?;
    Ok(true)
}

async fn wait(
    ops: &dyn ImageOps,
    task: Option<pve_client::Upid>,
    timeout: Duration,
) -> Result<(), Error> {
    if let Some(task) = task {
        ops.wait_task(&task, timeout).await.map_err(pve)?;
    }
    Ok(())
}

fn pve(error: PveError) -> Error {
    match error {
        PveError::ReadOnly | PveError::QuorumUnavailable(_) => Error::ReadOnly,
        error => Error::Download(error.into()),
    }
}
