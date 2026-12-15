//! Reap a failed saved-image build: clone, source snapshot, disks, then the VMID.

use super::*;

impl ImportWorker {
    pub(super) async fn reap_failed_save(
        &self,
        pool: &PgPool,
        build: Uuid,
        source_id: Option<Uuid>,
    ) -> Result<(), Error> {
        let Some((allocated, node, storage, source_vmid, settled)) =
            sqlx::query_as::<_, (i32, String, String, Option<i32>, bool)>(
                "select template_vmid, import_download_node, import_download_storage, v.vmid,
                    coalesce(uuid_extract_timestamp(template_create_token)
                    < now() - interval '2 minutes', true)
             from image_builds b left join virtual_machines v on v.id = b.from_vm_id
             where b.id = $1 and test_result = 'failed'
               and template_vmid is not null and import_test_vmid is null",
            )
            .bind(build)
            .fetch_optional(pool)
            .await?
        else {
            return Ok(());
        };
        let target = to_vmid(allocated)?;
        if let Some(source) = source_vmid {
            check_idle(&self.pve, &node, to_vmid(source)?).await?;
        }
        check_idle(&self.pve, &node, target).await?;
        let description = format!("nephos-create-token={build}");
        match self.find_save_clone(allocated, &description).await? {
            Some(vm) => {
                wait(&self.pve, self.pve.stop_vm(vm.vmid).await?).await?;
                let blocked = |reason| PveError::RecoveryBlocked {
                    node: node.clone(),
                    vmid: target,
                    reason,
                };
                let source = source_vmid.ok_or_else(|| {
                    blocked("the source is gone, so the saved clone cannot be verified")
                })?;
                let task = self
                    .pve
                    .reclaim_image_clone(&node, to_vmid(source)?, target, build)
                    .await
                    .map_err(|error| match error {
                        PveError::Guard(_) => {
                            blocked("the stranded guest does not match the build's reservation")
                        }
                        error => error,
                    })?;
                wait(&self.pve, task).await?;
            }
            None if !settled => return Err(Error::CleanupPending),
            None => {}
        }
        self.remove_save_snapshot(source_vmid.zip(source_id), build)
            .await?;
        while let Some(task) = self
            .pve
            .free_snapshot_clone_disk(&node, &storage, target)
            .await
            .map_err(|error| match error {
                PveError::Guard(_) => PveError::RecoveryBlocked {
                    node: node.clone(),
                    vmid: target,
                    reason: "a disk at the reserved VMID is not verifiably this build's",
                },
                error => error,
            })?
        {
            wait(&self.pve, Some(task)).await?;
        }
        let mut tx = pool.begin().await?;
        sqlx::query(
            "update image_builds set template_vmid = null, template_create_token = null,
                 template_created_at = null, import_download_node = null,
                 import_download_storage = null, save_clone_upid = null
             where id = $1",
        )
        .bind(build)
        .execute(&mut *tx)
        .await?;
        release_vmid_in(&mut tx, allocated).await?;
        tx.commit().await?;
        Ok(())
    }
}
