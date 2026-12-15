//! Resumes a guarded full clone and publishes or cleans up its destination.

mod cleanup;

use pve_client::{CloneRequest, Error as PveError, PveClient, Upid, Vm, VmConfigUpdate};
use serde::{Deserialize, Serialize};
use sqlx::{Connection, PgConnection, PgPool, types::Json};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::templates::{claim_template_vmid_in, to_vmid};

use super::{CopyState, media::external_media};
use crate::import::{Error, SaveError, TASK_TIMEOUT};

use self::cleanup::{cleanup, fail, require_operator};

const RECOVERY_WINDOW: time::Duration = time::Duration::minutes(2);

#[derive(Serialize, Deserialize)]
pub(super) struct Attempt {
    source_vmid: u32,
    target: i32,
    node: String,
    storage: String,
    submitted_at: OffsetDateTime,
    clone_task: Option<String>,
    template_started_at: Option<OffsetDateTime>,
    template_task: Option<String>,
    cleaning: bool,
}

/// Returns false for builds that belong to the normal import path.
pub(in crate::import) async fn run(
    pool: &PgPool,
    pve: &PveClient,
    storage: &str,
    build: Uuid,
) -> Result<bool, Error> {
    let copy: Option<(Json<CopyState>, bool)> = sqlx::query_as(
        "select catalog_copy, test_result = 'pending' from image_builds
         where id = $1 and catalog_copy is not null",
    )
    .bind(build)
    .fetch_optional(pool)
    .await?;
    let Some((Json(mut state), pending)) = copy else {
        return Ok(false);
    };
    if !pending {
        return Ok(true);
    }

    let name = format!("nephos-catalog-{build}");
    let mut attempt = if let Some(attempt) = state.attempt.take() {
        attempt
    } else {
        let Some(attempt) = start(pool, pve, storage, build, &state, &name).await? else {
            return Ok(true);
        };
        attempt
    };
    if !attempt.cleaning {
        match complete(pool, pve, build, &name, &mut attempt).await {
            Ok(()) => publish(pool, build, &state.test_result).await?,
            Err(Error::Download(crate::download::Error::Pve(
                error @ (PveError::TaskFailed { .. } | PveError::TaskMissing { .. }),
            ))) => {
                tracing::warn!(%build, %error, "catalog image copy failed, cleaning up");
                attempt.cleaning = true;
                save_attempt(pool, build, &attempt).await?;
            }
            Err(error) => return Err(error),
        }
    }
    if attempt.cleaning {
        match cleanup(pool, pve, build, &name, &attempt).await {
            Ok(()) => {}
            // Cleanup errors the scoped token cannot resolve arrive through the
            // save wrapper, as they do for the saved-image flow. Retrying would
            // loop forever, so fail the build, keep its VMID reservation, and
            // log the operator action.
            Err(Error::Save(SaveError::Pve(
                ref error @ (PveError::RecoveryUnavailable { .. }
                | PveError::RecoveryBlocked { .. }
                | PveError::OperatorLockRequired { .. }
                | PveError::OperatorActionRequired { .. }),
            ))) => {
                require_operator(pool, build).await?;
                tracing::warn!(
                    %build,
                    reason = %error,
                    "catalog image copy cleanup requires operator action"
                );
            }
            Err(error) => return Err(error),
        }
    }
    Ok(true)
}

async fn start(
    pool: &PgPool,
    pve: &PveClient,
    storage: &str,
    build: Uuid,
    state: &CopyState,
    name: &str,
) -> Result<Option<Attempt>, Error> {
    // Keep the source rows locked through submission, while a separate
    // transaction commits the destination checkpoint before the remote write.
    let mut source_conn = PgConnection::connect_with(&pool.connect_options()).await?;
    let mut source_tx = source_conn.begin().await?;
    let source: Option<(i32, Option<Uuid>)> = sqlx::query_as(
        "select b.template_vmid, b.template_create_token
         from image_builds b join image_releases r on r.id = b.release_id
         join projects p on p.id = r.project_id
         where b.id = $1 and p.id = $2 and p.deleting_at is null
           and b.test_result = $3::test_result and b.removed_at is null
           and b.template_vmid is not null for share of p, r, b",
    )
    .bind(state.source)
    .bind(state.project)
    .bind(&state.test_result)
    .fetch_optional(&mut *source_tx)
    .await?;
    let source = match source {
        Some((id, token)) => find_source(pve, id, token).await?,
        None => None,
    };
    let Some(source) = source else {
        fail(pool, build).await?;
        return Ok(None);
    };
    if pve
        .node_has_active_vm_mutations(&source.node, source.vmid)
        .await?
    {
        return Err(Error::CopyPending);
    }
    let mut tx = pool.begin().await?;
    let pending: bool = sqlx::query_scalar(
        "select test_result = 'pending' from image_builds where id = $1 for update",
    )
    .bind(build)
    .fetch_one(&mut *tx)
    .await?;
    if !pending {
        return Ok(None);
    }
    let min = i32::try_from(pve.guard().min_vmid()).map_err(|_| Error::NoStorage)?;
    let target = claim_template_vmid_in(&mut tx, build, min).await?;
    tx.commit().await?;
    let target_vmid = to_vmid(target)?;
    match pve
        .check_snapshot_clone_target(&source.node, storage, target_vmid)
        .await
    {
        Ok(()) => {}
        Err(PveError::Guard(_)) => {
            fail(pool, build).await?;
            return Ok(None);
        }
        Err(error) => return Err(error.into()),
    }
    let Some(post) = pve
        .prepare_vm_clone(&CloneRequest {
            source_vmid: source.vmid,
            new_vmid: target_vmid,
            name: Some(name.to_owned()),
            target_node: None,
            storage: Some(storage.to_owned()),
        })
        .await?
    else {
        fail(pool, build).await?;
        return Ok(None);
    };
    let mut attempt = Attempt {
        source_vmid: source.vmid,
        target,
        node: source.node,
        storage: storage.to_owned(),
        submitted_at: OffsetDateTime::now_utc(),
        clone_task: None,
        template_started_at: None,
        template_task: None,
        cleaning: false,
    };
    // Recover the exact source/target task after an uncertain submission.
    save_attempt(pool, build, &attempt).await?;
    match post.await {
        Ok(task) => attempt.clone_task = Some(task.to_string()),
        Err(error @ (PveError::ReadOnly | PveError::QuorumUnavailable(_))) => {
            sqlx::query(
                "update image_builds set catalog_copy = catalog_copy - 'attempt' where id = $1",
            )
            .bind(build)
            .execute(pool)
            .await?;
            return Err(error.into());
        }
        Err(error) => return Err(error.into()),
    }
    save_attempt(pool, build, &attempt).await?;
    source_tx.commit().await?;
    Ok(Some(attempt))
}

async fn find_source(pve: &PveClient, id: i32, token: Option<Uuid>) -> Result<Option<Vm>, Error> {
    let vmid = to_vmid(id)?;
    let vm = match pve.find_vm(vmid).await {
        Ok(vm) => vm,
        Err(PveError::Guard(_)) => None,
        Err(error) => return Err(error.into()),
    };
    Ok(vm.filter(|vm| {
        vm.config_str("template")
            .is_some_and(|value| matches!(value.as_str(), "1" | "true"))
            && !external_media(vm)
            && token.is_none_or(|token| {
                crate::testboot::create_token(vm.config_str("description").as_deref())
                    == Some(token)
            })
    }))
}

impl Attempt {
    async fn task(&self, pve: &PveClient, target: u32) -> Result<Option<Upid>, PveError> {
        if let Some(upid) = &self.clone_task {
            return Upid::parse(upid).map(Some);
        }
        pve.recover_snapshot_clone_task(
            &self.node,
            self.source_vmid,
            target,
            self.submitted_at.unix_timestamp().saturating_sub(5),
            (self.submitted_at + RECOVERY_WINDOW).unix_timestamp(),
        )
        .await
    }
}

async fn complete(
    pool: &PgPool,
    pve: &PveClient,
    build: Uuid,
    name: &str,
    attempt: &mut Attempt,
) -> Result<(), Error> {
    let target = to_vmid(attempt.target)?;
    if let Some(upid) = &attempt.template_task {
        return wait_copy_task(pve, &Upid::parse(upid)?, target).await;
    }
    if let Some(started) = attempt.template_started_at {
        if OffsetDateTime::now_utc() - started < RECOVERY_WINDOW
            || pve
                .node_has_active_vm_mutations(&attempt.node, target)
                .await?
        {
            return Err(Error::CopyPending);
        }
        // Proxmox sets its template flag before converting the disks. An
        // unconfirmed conversion must never be published based on that flag.
        return Err(unconfirmed("template conversion outcome is unknown"));
    }

    if let Some(upid) = attempt.task(pve, target).await? {
        if attempt.clone_task.is_none() {
            attempt.clone_task = Some(upid.to_string());
            save_attempt(pool, build, attempt).await?;
        }
        wait_copy_task(pve, &upid, attempt.source_vmid).await?;
    } else if OffsetDateTime::now_utc() - attempt.submitted_at < RECOVERY_WINDOW
        || pve
            .node_has_active_vm_mutations(&attempt.node, attempt.source_vmid)
            .await?
    {
        return Err(Error::CopyPending);
    } else {
        return Err(unconfirmed("no matching clone task"));
    }

    let Some(vm) = destination(pve, target, name).await? else {
        return Err(Error::CopyPending);
    };
    if vm.config.contains_key("lock") {
        return Err(Error::CopyPending);
    }
    let description = format!("nephos-create-token={build}");
    if vm.config_str("description").as_deref() != Some(&description) {
        pve.set_vm_config(
            target,
            &VmConfigUpdate::new()
                .set("description", description)
                .set("tags", format!("{};nephos-uid-{build}", pve.guard().tag())),
        )
        .await?;
    }
    attempt.template_started_at = Some(OffsetDateTime::now_utc());
    save_attempt(pool, build, attempt).await?;
    let task = match pve.make_template(target).await {
        Ok(Some(task)) => task,
        Ok(None) => return Err(unconfirmed("template conversion already started")),
        Err(
            error @ (PveError::ReadOnly | PveError::QuorumUnavailable(_) | PveError::Locked { .. }),
        ) => {
            attempt.template_started_at = None;
            save_attempt(pool, build, attempt).await?;
            return Err(error.into());
        }
        Err(error) => return Err(error.into()),
    };
    attempt.template_task = Some(task.to_string());
    save_attempt(pool, build, attempt).await?;
    wait_copy_task(pve, &task, target).await
}

async fn wait_copy_task(pve: &PveClient, task: &Upid, vmid: u32) -> Result<(), Error> {
    let result = pve.wait_task(task, TASK_TIMEOUT).await;
    if matches!(result, Err(PveError::TaskMissing { .. }))
        && pve.node_has_active_vm_mutations(task.node(), vmid).await?
    {
        return Err(Error::CopyPending);
    }
    Ok(result?)
}

fn unconfirmed(reason: &str) -> Error {
    PveError::TaskFailed {
        upid: "catalog copy".into(),
        exit_status: reason.to_owned(),
    }
    .into()
}

async fn destination(pve: &PveClient, target: u32, name: &str) -> Result<Option<Vm>, PveError> {
    let vm = pve.find_vm(target).await?;
    if vm
        .as_ref()
        .is_some_and(|vm| vm.config_str("name").as_deref() != Some(name))
    {
        return Err(pve_client::GuardViolation::NotOwned {
            kind: "catalog clone",
            id: target.to_string(),
            why: "the guest name does not match the destination build".into(),
        }
        .into());
    }
    Ok(vm)
}

async fn save_attempt(pool: &PgPool, build: Uuid, attempt: &Attempt) -> Result<(), sqlx::Error> {
    sqlx::query("update image_builds set catalog_copy['attempt'] = $2 where id = $1")
        .bind(build)
        .bind(Json(attempt))
        .execute(pool)
        .await?;
    Ok(())
}

async fn publish(pool: &PgPool, build: Uuid, result: &str) -> Result<(), sqlx::Error> {
    sqlx::query(
        "with ready as (
            update image_builds set test_result = $2::test_result, tested_at = now(),
                template_created_at = now(), template_create_token = id,
                catalog_copy = catalog_copy - 'attempt'
            where id = $1 and test_result = 'pending' returning release_id
         )
         update image_releases set offered = true where id in (select release_id from ready)",
    )
    .bind(build)
    .bind(result)
    .execute(pool)
    .await?;
    Ok(())
}
