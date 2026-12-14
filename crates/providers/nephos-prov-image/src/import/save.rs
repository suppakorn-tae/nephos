//! Admit and reconcile a project image made from a stopped Virtual Machine.

mod guest;
#[cfg(test)]
mod tests;

use nephos_ipam::release_vmid_in;
use pve_client::{CloneRequest, Upid};

use crate::templates::claim_template_vmid_in;

use super::{test_boot::boot_template, *};

mod admission;
use admission::source_vm;
pub use admission::{SaveError, SaveRequest};

impl ImportWorker {
    pub(super) async fn run_saved(&self, pool: &PgPool, build: Uuid) -> Result<bool, Error> {
        let Some(row) = sqlx::query_as::<_, SavedBuild>(
            "select b.from_vm_id, p.id as project, p.deleting_at is null as active,
                    b.template_vmid, b.import_download_node as node,
                    b.import_download_storage as storage, b.save_clone_upid,
                    b.template_created_at is not null as cleaned,
                    v.vmid as source_vmid,
                    coalesce(uuid_extract_timestamp(b.template_create_token)
                        < now() - interval '2 minutes', true) as settled,
                    b.test_result::text as result
             from image_builds b join image_releases r on r.id = b.release_id
             join projects p on p.id = r.project_id
             left join virtual_machines v on v.id = b.from_vm_id
             where b.id = $1 and b.reason = 'saved_vm' and b.removed_at is null",
        )
        .bind(build)
        .fetch_optional(pool)
        .await?
        else {
            return Ok(false);
        };
        match row.result.as_str() {
            "pending" => {
                let result = self.save_pending(pool, build, &row).await;
                if let Err(error) = result {
                    if retry_save(&error) {
                        return Err(error);
                    }
                    tracing::warn!(build_id = %build, %error, "saving project image failed");
                    mark_save_failed(pool, build).await?;
                }
            }
            "failed" => {}
            _ => return Ok(true),
        }
        self.reap_failed_save(pool, build, row.from_vm_id).await?;
        Ok(true)
    }

    async fn save_pending(
        &self,
        pool: &PgPool,
        build: Uuid,
        row: &SavedBuild,
    ) -> Result<(), Error> {
        let vmid_min = i32::try_from(self.pve.guard().min_vmid()).map_err(|_| Error::NoStorage)?;
        let config = TestBootConfig {
            vmid_min,
            ..Default::default()
        };
        let vms = PveOps::new(self.pve.clone());
        if resume_test_boot(pool, &vms, &config, build).await? {
            return Ok(());
        }
        if !row.active {
            return Err(Error::BuildSettled);
        }

        let description = format!("nephos-create-token={build}");
        let target = self
            .ensure_save_clone(pool, build, row, &description, vmid_min)
            .await?;
        if !row.cleaned {
            self.remove_save_snapshot(row.source_vmid.zip(row.from_vm_id), build)
                .await?;
            guest::clean(&self.pve, &target, &config).await?;
            sqlx::query("update image_builds set template_created_at = now() where id = $1")
                .bind(build)
                .execute(pool)
                .await?;
        }
        wait(&self.pve, self.pve.make_template(target.vmid).await?).await?;
        boot_template(pool, &vms, config, build).await
    }

    async fn ensure_save_clone(
        &self,
        pool: &PgPool,
        build: Uuid,
        row: &SavedBuild,
        description: &str,
        vmid_min: i32,
    ) -> Result<pve_client::Vm, Error> {
        if let Some(upid) = &row.save_clone_upid {
            let allocated = row.template_vmid.ok_or(Error::BuildSettled)?;
            wait(&self.pve, Some(Upid::parse(upid)?)).await?;
            return self
                .find_save_clone(allocated, description)
                .await?
                .ok_or(Error::CleanupPending);
        }
        if let Some(node) = &row.node {
            if let Some(source) = row.source_vmid {
                check_idle(&self.pve, node, to_vmid(source)?).await?;
            }
            if let Some(target) = row.template_vmid {
                check_idle(&self.pve, node, to_vmid(target)?).await?;
            }
        }
        if let Some(vmid) = row.template_vmid
            && let Some(vm) = self.find_save_clone(vmid, description).await?
        {
            return Ok(vm);
        }
        if !row.settled {
            return Err(Error::CleanupPending);
        }
        if row.cleaned {
            return Err(Error::BuildSettled);
        }
        let mut tx = pool.begin().await?;
        if !lock_import_project(&mut tx, build).await? {
            return Err(Error::BuildSettled);
        }
        let source_id = row.from_vm_id.ok_or(SaveError::NotFound)?;
        let source = source_vm(&mut tx, row.project, source_id).await?;
        let vm = source.verify(&self.pve).await?;
        let node = row.node.as_deref().unwrap_or(&vm.node);
        let storage = row.storage.as_deref().unwrap_or(&self.storage);
        if vm.node != node {
            return Err(PveError::WrongNode {
                vmid: vm.vmid,
                found: vm.node.clone(),
                expected: node.to_owned(),
            }
            .into());
        }
        check_idle(&self.pve, &vm.node, vm.vmid).await?;
        let allocated = claim_template_vmid_in(&mut tx, build, vmid_min).await?;
        let target = to_vmid(allocated)?;
        self.pve
            .check_saved_clone_target(node, storage, target)
            .await?;
        sqlx::query(
            "update image_builds set template_create_token = $2, import_download_node = $3,
                                     import_download_storage = $4
             where id = $1",
        )
        .bind(build)
        .bind(Uuid::now_v7())
        .bind(node)
        .bind(storage)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        self.pve
            .capture_image_source(vm.vmid, &source.identity, node, build, TASK_TIMEOUT)
            .await?;
        let req = CloneRequest {
            source_vmid: vm.vmid,
            new_vmid: target,
            name: Some(format!("nephos-saved-{build}")),
            target_node: None,
            storage: Some(storage.to_owned()),
        };
        // Keep a concurrent desired-power update or delete from crossing the
        // final admission check and clone submission. Release before waiting.
        let mut submit = pool.begin().await?;
        if !lock_import_project(&mut submit, build).await? {
            return Err(Error::BuildSettled);
        }
        let current = source_vm(&mut submit, row.project, source_id).await?;
        if current.vmid != source.vmid {
            return Err(SaveError::NotFound.into());
        }
        let task = self
            .pve
            .clone_stopped_image_source(&req, &current.identity, node, build)
            .await?;
        if let Some(upid) = &task {
            sqlx::query("update image_builds set save_clone_upid = $2 where id = $1")
                .bind(build)
                .bind(upid.as_str())
                .execute(&mut *submit)
                .await?;
        }
        submit.commit().await?;
        wait(&self.pve, task).await?;
        self.find_save_clone(allocated, description)
            .await?
            .ok_or(Error::CleanupPending)
    }

    async fn find_save_clone(
        &self,
        allocated: i32,
        description: &str,
    ) -> Result<Option<pve_client::Vm>, Error> {
        let vmid = to_vmid(allocated)?;
        let vm = self.pve.find_vm(vmid).await?;
        if let Some(vm) = &vm {
            if vm.config_str("description").as_deref() != Some(description) {
                return Err(SaveError::Conflict.into());
            }
            check_idle(&self.pve, &vm.node, vmid).await?;
        }
        Ok(vm)
    }

    async fn remove_save_snapshot(
        &self,
        source: Option<(i32, Uuid)>,
        build: Uuid,
    ) -> Result<(), Error> {
        if let Some((vmid, source)) = source {
            let task = self
                .pve
                .delete_image_source_snapshot(
                    to_vmid(vmid)?,
                    &format!("nephos-uid-{source}"),
                    build,
                )
                .await?;
            wait(&self.pve, task).await?;
        }
        Ok(())
    }

    async fn reap_failed_save(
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
                wait(&self.pve, self.pve.delete_vm(vm.vmid).await?).await?;
            }
            None if !settled => return Err(Error::CleanupPending),
            None => {}
        }
        self.remove_save_snapshot(source_vmid.zip(source_id), build)
            .await?;
        while let Some(task) = self
            .pve
            .free_saved_clone_disk(&node, &storage, target)
            .await?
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

#[derive(sqlx::FromRow)]
struct SavedBuild {
    from_vm_id: Option<Uuid>,
    project: Uuid,
    active: bool,
    template_vmid: Option<i32>,
    node: Option<String>,
    storage: Option<String>,
    save_clone_upid: Option<String>,
    cleaned: bool,
    source_vmid: Option<i32>,
    settled: bool,
    result: String,
}

async fn mark_save_failed(pool: &PgPool, build: Uuid) -> Result<(), Error> {
    let changed = sqlx::query(
        "update image_builds set test_result = 'failed', tested_at = now()
         where id = $1 and test_result = 'pending' and import_test_vmid is null",
    )
    .bind(build)
    .execute(pool)
    .await?;
    if changed.rows_affected() == 0 {
        let still_pending: bool = sqlx::query_scalar(
            "select exists(select 1 from image_builds where id = $1 and test_result = 'pending')",
        )
        .bind(build)
        .fetch_one(pool)
        .await?;
        if still_pending {
            return Err(Error::CleanupPending);
        }
    }
    Ok(())
}

fn to_vmid(allocated: i32) -> Result<u32, Error> {
    u32::try_from(allocated).map_err(|_| crate::testboot::Error::BadVmid(allocated).into())
}

async fn check_idle(pve: &PveClient, node: &str, vmid: u32) -> Result<(), PveError> {
    if pve.node_has_active_vm_mutations(node, vmid).await? {
        return Err(PveError::Locked {
            vmid,
            lock: "active task".into(),
        });
    }
    Ok(())
}

async fn wait(pve: &PveClient, task: Option<pve_client::Upid>) -> Result<(), PveError> {
    if let Some(upid) = task {
        pve.wait_task(&upid, TASK_TIMEOUT).await?;
    }
    Ok(())
}

fn retry_save(error: &Error) -> bool {
    matches!(
        error,
        Error::Sql(_)
            | Error::TestVmid(_)
            | Error::CleanupPending
            | Error::ReadOnly
            | Error::Save(
                SaveError::Sql(_)
                    | SaveError::Pve(
                        PveError::Transport(_)
                            | PveError::Decode(_)
                            | PveError::Locked { .. }
                            | PveError::ReadOnly
                            | PveError::QuorumUnavailable(_)
                            | PveError::TaskTimeout { .. }
                            | PveError::InvalidUpid(_)
                            | PveError::Api {
                                status: 502..=504,
                                ..
                            }
                    )
            )
            | Error::TestBoot(crate::testboot::Error::Pve(_))
    )
}

impl From<PveError> for Error {
    fn from(error: PveError) -> Self {
        match error {
            PveError::ReadOnly | PveError::QuorumUnavailable(_) => Self::ReadOnly,
            PveError::ImageSourceNotStopped { .. } => SaveError::NotStopped.into(),
            error => SaveError::Pve(error).into(),
        }
    }
}
