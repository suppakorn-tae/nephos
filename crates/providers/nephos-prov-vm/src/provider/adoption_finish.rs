//! Apply the committed adoption decision and settle the pending VM.

use std::ops::ControlFlow;

use pve_client::{AdoptionCloneRequest, ConfirmedAdoptionSource, VmidOccupancy};
use sqlx::{PgConnection, Postgres, Transaction};

use super::adoption_prepare::{
    SUBMITTING as CLONE_SUBMITTING, adoption_vmid, copy_identity, invalid, source_identity,
};
use super::*;

const SUBMITTING: &str = "submitting";
const ALREADY_STOPPED: &str = "already-stopped";

#[derive(sqlx::FromRow, PartialEq)]
struct Adoption {
    status: String,
    decision: Option<String>,
    vm_id: Option<Uuid>,
    source_vmid: i32,
    source_identity: Option<String>,
    copy_smbios_uuid: Option<String>,
    copy_vmgenid: Option<String>,
    finalize_state: Option<String>,
    source_stop_task_upid: Option<String>,
    source_delete_task_upid: Option<String>,
    copy_delete_task_upid: Option<String>,
}

#[derive(sqlx::FromRow, PartialEq)]
struct PendingVm {
    id: Uuid,
    name: String,
    vmid: i32,
    subnet_id: Uuid,
    reserved: bool,
    clone_task: Option<String>,
}

#[derive(Clone, Copy)]
enum Write {
    Finalize,
    StopSource,
    DeleteSource,
    DeleteCopy,
}

impl VmProvider {
    /// Advance confirm or rollback after admission has recorded the decision.
    pub async fn finish_adoption(ctx: &VmCtx, id: Uuid) -> Result<Outcome> {
        match Self::finish_adoption_step(ctx, id).await? {
            ControlFlow::Continue(outcome) => Ok(outcome),
            ControlFlow::Break(tx) => {
                tx.commit().await?;
                Ok(Outcome::Done)
            }
        }
    }

    /// Advance the decision, handing terminal changes to the caller to commit
    /// together with its operation record.
    pub async fn finish_adoption_step(
        ctx: &VmCtx,
        id: Uuid,
    ) -> Result<ControlFlow<Transaction<'static, Postgres>, Outcome>> {
        let mut tx = ctx.pool.begin().await?;
        let adoption = Adoption::load(&mut tx, id).await?;
        match (adoption.decision.as_deref(), adoption.status.as_str()) {
            (Some("confirm"), "confirmed") | (Some("rollback"), "rolled_back") => {
                return Ok(ControlFlow::Continue(Outcome::Done));
            }
            (Some("confirm"), "awaiting_confirm") => {}
            (Some("rollback"), "copying" | "awaiting_confirm" | "failed")
                if adoption.finalize_state.is_none()
                    && adoption.source_stop_task_upid.is_none()
                    && adoption.source_delete_task_upid.is_none() => {}
            _ => {
                return Err(invalid(
                    "adoption status does not permit the recorded decision",
                ));
            }
        }
        let vm = PendingVm::load(&mut tx, id).await?;
        let vmid = adoption_vmid(vm.vmid)?;
        let source_vmid = adoption_vmid(adoption.source_vmid)?;
        ctx.pve
            .guard()
            .check_vmid(vmid)
            .map_err(pve_client::Error::from)?;
        if source_vmid == vmid {
            return Err(invalid("adoption source and copy share a VMID"));
        }
        let identity = copy_identity(
            adoption.copy_smbios_uuid.as_deref(),
            adoption.copy_vmgenid.as_deref(),
        )?;
        let rollback = adoption.decision.as_deref() == Some("rollback");
        let Some(task) = vm.clone_task.as_deref() else {
            if rollback
                && adoption.status != "awaiting_confirm"
                && identity.is_none()
                && adoption.copy_delete_task_upid.is_none()
            {
                return release(ctx, tx, id, &vm, vmid)
                    .await
                    .map(ControlFlow::Break);
            }
            return Err(invalid("adoption is missing its clone checkpoint"));
        };
        if task == CLONE_SUBMITTING {
            return Err(invalid("clone submission has no recorded task"));
        }
        let clone = checked_upid(task, "qmclone", source_vmid)?;
        if rollback && adoption.copy_delete_task_upid.is_none() && !task_done(ctx, &clone).await? {
            return Ok(ControlFlow::Continue(wait(
                "the adoption clone is still running",
                TASK_WAIT_AFTER,
            )));
        }
        let identity =
            identity.ok_or_else(|| invalid("adoption is missing recorded copy identity"))?;
        let req = AdoptionCloneRequest {
            adoption_id: id,
            source_vmid,
            source_identity: source_identity(adoption.source_identity.as_deref())?,
            new_vmid: vmid,
            name: vm.name.clone(),
        };

        let retire = ConfirmedAdoptionSource {
            source_vmid,
            source_identity: req.source_identity.clone(),
            copy_vmid: vmid,
            copy_identity: identity.clone(),
        };
        let action = if rollback {
            if let Some(task) = &adoption.copy_delete_task_upid {
                if !task_done(ctx, &checked_upid(task, "qmdestroy", vmid)?).await? {
                    return Ok(ControlFlow::Continue(wait(
                        "the adoption copy delete is still running",
                        TASK_WAIT_AFTER,
                    )));
                }
                return release(ctx, tx, id, &vm, vmid)
                    .await
                    .map(ControlFlow::Break);
            }
            Write::DeleteCopy
        } else if !vm.reserved || adoption.copy_delete_task_upid.is_some() {
            return Err(invalid(
                "adoption has no reserved address or copy cleanup has begun",
            ));
        } else if adoption.finalize_state.as_deref() != Some("done") {
            if adoption.source_stop_task_upid.is_some()
                || adoption.source_delete_task_upid.is_some()
            {
                return Err(invalid("source retirement precedes copy finalization"));
            }
            Write::Finalize
        } else if let Some(stop) = adoption.source_stop_task_upid.as_deref() {
            if let Some(task) = &adoption.source_delete_task_upid {
                if !task_done(ctx, &checked_upid(task, "qmdestroy", source_vmid)?).await? {
                    return Ok(ControlFlow::Continue(wait(
                        "the adoption source delete is still running",
                        TASK_WAIT_AFTER,
                    )));
                }
                return publish(tx, id, &vm).await.map(ControlFlow::Break);
            }
            if stop != ALREADY_STOPPED
                && !task_done(ctx, &checked_upid(stop, "qmstop", source_vmid)?).await?
            {
                return Ok(ControlFlow::Continue(wait(
                    "the adoption source stop is still running",
                    TASK_WAIT_AFTER,
                )));
            }
            Write::DeleteSource
        } else if adoption.source_delete_task_upid.is_some() {
            return Err(invalid("source delete precedes the stop checkpoint"));
        } else {
            Write::StopSource
        };

        let mut tx = action.claim(ctx, tx, id, adoption, &vm).await?;
        let checkpoint = match action {
            Write::Finalize => ctx
                .pve
                .finish_adoption_clone(&req, &clone, &identity)
                .await
                .map(|()| "done".into()),
            Write::StopSource => {
                ctx.pve.stop_adoption_source(&retire).await.map(|task| {
                    task.map_or_else(|| ALREADY_STOPPED.into(), |upid| upid.to_string())
                })
            }
            Write::DeleteSource => ctx
                .pve
                .delete_adoption_source(&retire)
                .await
                .and_then(|task| {
                    task.map(|upid| upid.to_string()).ok_or_else(|| {
                        pve_client::Error::Decode("missing source deletion task".into())
                    })
                }),
            Write::DeleteCopy => ctx
                .pve
                .delete_adoption_copy(&req, &clone, &identity)
                .await
                .map(|upid| upid.to_string()),
        };
        match checkpoint {
            Ok(value) => {
                action.set(&mut tx, id, Some(&value)).await?;
                tx.commit().await?;
                Ok(ControlFlow::Continue(wait(
                    "the adoption advanced to its next checkpoint",
                    TASK_WAIT_AFTER,
                )))
            }
            Err(error) => {
                // These errors come from local checks before the write request.
                if matches!(
                    error,
                    pve_client::Error::Guard(_) | pve_client::Error::Locked { .. }
                ) {
                    action.set(&mut tx, id, None).await?;
                    tx.commit().await?;
                }
                Err(error.into())
            }
        }
    }
}

impl Adoption {
    async fn load(conn: &mut PgConnection, id: Uuid) -> Result<Self> {
        sqlx::query_as(
            "select status::text, decision, vm_id, source_vmid, source_identity, copy_smbios_uuid,
                    copy_vmgenid, finalize_state, source_stop_task_upid, source_delete_task_upid,
                    copy_delete_task_upid
             from adoptions where id = $1 and method = 'full_clone' for update",
        )
        .bind(id)
        .fetch_optional(conn)
        .await?
        .ok_or_else(|| invalid("full clone adoption is missing"))
    }
}

impl PendingVm {
    async fn load(conn: &mut PgConnection, id: Uuid) -> Result<Self> {
        sqlx::query_as(
            "select v.id, r.name, v.vmid, v.subnet_id, v.private_ip is not null as reserved,
                    v.pve_task_upid as clone_task
             from adoptions a join virtual_machines v on v.id = a.vm_id
             join resources r on r.id = v.id and r.project_id = a.project_id
             where a.id = $1 and v.image_build_id is null
               and r.phase in ('pending', 'provisioning', 'error') for update of v, r",
        )
        .bind(id)
        .fetch_optional(conn)
        .await?
        .ok_or_else(|| invalid("adoption has no pending copy"))
    }
}

impl Write {
    async fn claim(
        self,
        ctx: &VmCtx,
        mut tx: Transaction<'static, Postgres>,
        id: Uuid,
        mut adoption: Adoption,
        vm: &PendingVm,
    ) -> Result<Transaction<'static, Postgres>> {
        let checkpoint = match self {
            Self::Finalize => &mut adoption.finalize_state,
            Self::StopSource => &mut adoption.source_stop_task_upid,
            Self::DeleteSource => &mut adoption.source_delete_task_upid,
            Self::DeleteCopy => &mut adoption.copy_delete_task_upid,
        };
        if checkpoint.is_some() {
            return Err(invalid(
                "adoption write has no recorded result; inspect it before retrying",
            ));
        }
        self.set(&mut tx, id, Some(SUBMITTING)).await?;
        tx.commit().await?;
        *checkpoint = Some(SUBMITTING.into());

        // Only this call owns the submission. Recheck after committing the claim,
        // then hold the row locks until the response is checkpointed.
        let mut tx = ctx.pool.begin().await?;
        if Adoption::load(&mut tx, id).await? != adoption
            || PendingVm::load(&mut tx, id).await? != *vm
        {
            return Err(invalid("adoption changed before its write was submitted"));
        }
        Ok(tx)
    }

    async fn set(self, conn: &mut PgConnection, id: Uuid, value: Option<&str>) -> Result<()> {
        let query = match self {
            Self::Finalize => "update adoptions set finalize_state = $2 where id = $1",
            Self::StopSource => "update adoptions set source_stop_task_upid = $2 where id = $1",
            Self::DeleteSource => "update adoptions set source_delete_task_upid = $2 where id = $1",
            Self::DeleteCopy => "update adoptions set copy_delete_task_upid = $2 where id = $1",
        };
        sqlx::query(query)
            .bind(id)
            .bind(value)
            .execute(conn)
            .await?;
        Ok(())
    }
}

fn checked_upid(task: &str, kind: &str, vmid: u32) -> Result<Upid> {
    if task == SUBMITTING {
        return Err(invalid(
            "adoption write has no recorded task; inspect it before retrying",
        ));
    }
    let upid = Upid::parse(task)?;
    let mut parts = task.split(':').skip(5);
    if parts.next() != Some(kind) || parts.next() != Some(vmid.to_string().as_str()) {
        return Err(invalid(
            "task does not match the recorded adoption guest and action",
        ));
    }
    Ok(upid)
}

async fn task_done(ctx: &VmCtx, upid: &Upid) -> Result<bool> {
    let status = ctx.pve.task_status(upid).await?;
    match (status.status.as_str(), status.exitstatus.as_deref()) {
        ("running", None) => Ok(false),
        ("stopped", Some("OK")) => Ok(true),
        ("stopped", _) => Err(pve_client::Error::TaskFailed {
            upid: upid.to_string(),
            exit_status: status.exitstatus.unwrap_or_default(),
        }
        .into()),
        _ => Err(invalid("adoption task state is ambiguous")),
    }
}

async fn publish(
    mut tx: Transaction<'static, Postgres>,
    id: Uuid,
    vm: &PendingVm,
) -> Result<Transaction<'static, Postgres>> {
    sqlx::query(
        "update resources set phase = 'ready', observed_generation = generation,
                    error_reason = null, error_hint = null, updated_at = now() where id = $1",
    )
    .bind(vm.id)
    .execute(&mut *tx)
    .await?;
    sqlx::query("update virtual_machines set pve_task_upid = null where id = $1")
        .bind(vm.id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("update adoptions set status = 'confirmed', confirmed_at = now() where id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    Ok(tx)
}

async fn release(
    ctx: &VmCtx,
    mut tx: Transaction<'static, Postgres>,
    id: Uuid,
    vm: &PendingVm,
    vmid: u32,
) -> Result<Transaction<'static, Postgres>> {
    if ctx.pve.vmid_occupancy(vmid).await? != VmidOccupancy::Free {
        return Err(invalid("copy VMID is still occupied"));
    }
    sqlx::query("delete from resources where id = $1")
        .bind(vm.id)
        .execute(&mut *tx)
        .await?;
    nephos_ipam::release_vmid_in(&mut tx, vm.vmid).await?;
    if vm.reserved {
        nephos_store::gateways::bump_for_subnet(&mut *tx, vm.subnet_id).await?;
    }
    sqlx::query("update adoptions set status = 'rolled_back' where id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    Ok(tx)
}
