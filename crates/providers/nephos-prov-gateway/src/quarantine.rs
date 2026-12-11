//! Bounds teardown without releasing VMIDs whose fate remains unknown.

use std::time::Duration;

use nephos_core::provider::Outcome;
use nephos_core::resource::Resource;
use pve_client::{Lxc, VmidOccupancy};
use sqlx::types::Json;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::provider::{database_error, lock_project_for_vmid};
use crate::task::{named_wait, preflight_failed};
use crate::teardown::Target;
use crate::{GatewayCtx, GatewaySpec, GatewayStatus, creation, teardown};

pub(crate) const INTENT_SETTLE: Duration = Duration::from_secs(600);
const RECHECK: Duration = Duration::from_secs(30);

#[derive(
    Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize, utoipa::ToSchema,
)]
#[serde(transparent)]
#[schema(value_type = String, format = DateTime)]
pub(crate) struct IntentSince(#[serde(with = "time::serde::rfc3339")] pub(crate) OffsetDateTime);

pub(crate) async fn observe_loaded(
    ctx: &GatewayCtx,
    id: Uuid,
    status: &mut GatewayStatus,
    stale: Option<u32>,
) -> Result<(), Outcome> {
    let active = status.ct_vmid.filter(|&vmid| {
        !status.created
            || creation::pending(status, vmid)
            || status.pending_create_vmids.is_none()
            || teardown::fallback_pending(status)
    });
    for vmid in [active, stale].into_iter().flatten() {
        if creation::pending(status, vmid) || !teardown::has_destroy_proof(status, vmid) {
            observe(ctx, id, status, vmid).await?;
        }
    }
    Ok(())
}

/// Persist a deadline before reading Proxmox, including for legacy rows.
pub(crate) async fn observe(
    ctx: &GatewayCtx,
    id: Uuid,
    status: &mut GatewayStatus,
    vmid: u32,
) -> Result<IntentSince, Outcome> {
    let initial = status
        .unproven_since
        .get(&vmid)
        .copied()
        .unwrap_or_else(|| IntentSince(ctx.now()));
    let (field, timestamps) = if creation::pending(status, vmid) {
        ("create_intent_since", &mut status.create_intent_since)
    } else {
        ("unproven_since", &mut status.unproven_since)
    };
    if let Some(&since) = timestamps.get(&vmid) {
        return Ok(since);
    }
    let key = vmid.to_string();
    let saved: Option<Json<IntentSince>> = sqlx::query_scalar(
        "update resources set status = jsonb_set(status, array[$2],
             jsonb_build_object($3::text, $4::jsonb) || coalesce(status->($2::text), '{}'::jsonb))
         where id = $1 and exists (select 1 from vpc_gateways
             where id = $1 and $5 in (ct_vmid, stale_ct_vmid))
         returning status #> array[$2, $3]",
    )
    .bind(id)
    .bind(field)
    .bind(key)
    .bind(Json(initial))
    .bind(vmid as i32)
    .fetch_optional(&ctx.pool)
    .await
    .map_err(db_failed)?;
    let Some(Json(since)) = saved else {
        return Err(slot_changed());
    };
    timestamps.insert(vmid, since);
    Ok(since)
}

pub(crate) async fn inspect_active(
    ctx: &GatewayCtx,
    r: &mut Resource<GatewaySpec, GatewayStatus>,
) -> Result<Option<Lxc>, Outcome> {
    let Some(vmid) = r
        .status
        .ct_vmid
        .filter(|&vmid| !teardown::has_destroy_proof(&r.status, vmid))
    else {
        return Ok(None);
    };
    let found = ctx
        .pve
        .find_lxc(vmid)
        .await
        .map_err(|error| preflight_failed("find the gateway container", error))?;
    if found.is_none() {
        observe(ctx, r.id.as_uuid(), &mut r.status, vmid).await?;
    }
    Ok(found)
}

pub(crate) async fn settle_blocked(
    ctx: &GatewayCtx,
    r: &mut Resource<GatewaySpec, GatewayStatus>,
    blocked: Outcome,
) -> Outcome {
    let existing = match inspect_active(ctx, r).await {
        Ok(existing) => existing,
        Err(outcome) => return outcome,
    };
    let id = r.id.as_uuid();
    if let Some(vmid) = r.status.ct_vmid
        && !teardown::has_destroy_proof(&r.status, vmid)
    {
        match existing {
            None => {
                if let Err(outcome) =
                    settle_absent(ctx, id, &mut r.status, vmid, Target::Active, None).await
                {
                    return outcome;
                }
            }
            Some(lxc) if r.status.node.as_deref() == Some(lxc.node.as_str()) => {
                match ctx.pve.lxc_status(vmid).await {
                    Ok(state) if state.lock.is_none() => {
                        if let Err(outcome) =
                            creation::confirm(&ctx.pool, id, &mut r.status, vmid).await
                        {
                            return outcome;
                        }
                    }
                    Ok(_) => {}
                    Err(error) => {
                        return preflight_failed("read the gateway container status", error);
                    }
                }
            }
            Some(_) => {}
        }
    }
    blocked
}

/// Complete both lookup pairs. The caller already observed the first pool miss.
pub(crate) async fn settle_absent(
    ctx: &GatewayCtx,
    id: Uuid,
    status: &mut GatewayStatus,
    vmid: u32,
    target: Target<'_>,
    unavailable_task: Option<&str>,
) -> Result<Option<Lxc>, Outcome> {
    let now = ctx.now();
    let since = observe(ctx, id, status, vmid).await?;
    let settles_at = since.0 + INTENT_SETTLE;
    if now < settles_at {
        let remaining = Duration::try_from(settles_at - now).unwrap_or(RECHECK);
        let rule = if creation::pending(status, vmid) {
            "R4'"
        } else {
            "R7"
        };
        return Err(named_wait(
            format!("{rule} settling until {settles_at}"),
            remaining.min(RECHECK),
        ));
    }

    require_free(ctx, vmid).await?;
    let found = ctx
        .pve
        .find_lxc(vmid)
        .await
        .map_err(|error| preflight_failed("recheck gateway container absence", error))?;
    if found.is_none() {
        require_free(ctx, vmid).await?;
        quarantine(ctx, id, status, vmid, target, since, unavailable_task).await?;
    }
    Ok(found)
}

async fn require_free(ctx: &GatewayCtx, vmid: u32) -> Result<(), Outcome> {
    match ctx.pve.vmid_occupancy(vmid).await {
        Ok(VmidOccupancy::Free) => Ok(()),
        Ok(VmidOccupancy::Occupied) => Err(named_wait(
            "R7 waiting for cluster-wide gateway VMID absence",
            RECHECK,
        )),
        Err(error) => {
            tracing::warn!(%error, vmid, "gateway VMID occupancy is unavailable");
            Err(named_wait(
                "R7 waiting for a guarded VMID occupancy check",
                RECHECK,
            ))
        }
    }
}

async fn quarantine(
    ctx: &GatewayCtx,
    id: Uuid,
    status: &mut GatewayStatus,
    vmid: u32,
    target: Target<'_>,
    since: IntentSince,
    unavailable_task: Option<&str>,
) -> Result<(), Outcome> {
    let mut tx = ctx.pool.begin().await.map_err(db_failed)?;
    lock_project_for_vmid(&mut tx, id)
        .await
        .map_err(Outcome::Failed)?;
    let (active, stale) = sqlx::query_as::<_, (Option<i32>, Option<i32>)>(
        "select ct_vmid, stale_ct_vmid from vpc_gateways where id = $1 for update",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await
    .map_err(db_failed)?;
    let stored = if matches!(target, Target::Stale { .. }) {
        stale
    } else {
        active
    };
    if stored != Some(vmid as i32) {
        return Err(slot_changed());
    }
    let saved: Json<GatewayStatus> =
        sqlx::query_scalar("select status from resources where id = $1 for update")
            .bind(id)
            .fetch_one(&mut *tx)
            .await
            .map_err(db_failed)?;
    let Json(mut saved) = saved;
    let intent = creation::pending(status, vmid);
    let saved_since = if intent {
        &saved.create_intent_since
    } else {
        &saved.unproven_since
    };
    let saved_task = saved
        .stale_task
        .as_ref()
        .filter(|task| task.vmid == vmid as i32)
        .map(|task| task.upid.as_str())
        .or_else(|| {
            saved
                .task
                .as_deref()
                .filter(|_| saved.ct_vmid == Some(vmid))
        });
    if saved_since.get(&vmid) != Some(&since)
        || creation::pending(&saved, vmid) != intent
        || saved.removals.get(&vmid) != status.removals.get(&vmid)
        || saved_task.is_some_and(|task| {
            (creation::is_create_task(task) && Some(task) != unavailable_task)
                || crate::task::TaskKind::of(task) == crate::task::TaskKind::Destroy
        })
    {
        return Err(slot_changed());
    }

    sqlx::query("insert into quarantined_vmids (vmid, gateway_id, reason) values ($1, $2, $3)")
        .bind(vmid as i32)
        .bind(id)
        .bind(if intent {
            "create outcome unknown after INTENT_SETTLE"
        } else {
            "VMID fate unknown after INTENT_SETTLE"
        })
        .execute(&mut *tx)
        .await
        .map_err(db_failed)?;
    sqlx::query(target.clear_slot_sql())
        .bind(id)
        .bind(vmid as i32)
        .execute(&mut *tx)
        .await
        .map_err(db_failed)?;
    let pending = saved.pending_create_vmids.get_or_insert_with(Vec::new);
    pending.retain(|&pending| pending != vmid);
    sqlx::query(
        "update resources set status = jsonb_set(
             (status - array_remove(array[
                 case when status->'fallback_vmid' = $3 then 'fallback_vmid' end,
                 case when status#>'{stale_task,vmid}' = $3 then 'stale_task' end,
                 case when status->'ct_vmid' = $3 then 'task' end,
                 case when status->'ct_vmid' = $3 then 'ct_vmid' end,
                 case when status->'ct_vmid' = $3 then 'created' end,
                 case when status->'ct_vmid' = $3 then 'config_bumped_generation' end
             ], null)) #- array['create_intent_since', $4] #- array['unproven_since', $4] #- array['removals', $4],
             '{pending_create_vmids}', $2)
         where id = $1",
    )
    .bind(id)
    .bind(Json(&pending))
    .bind(Json(vmid))
    .bind(vmid.to_string())
    .execute(&mut *tx)
    .await
    .map_err(db_failed)?;
    tx.commit().await.map_err(db_failed)?;
    target.set_checkpoint(status, vmid, None);
    if !matches!(target, Target::Stale { .. }) {
        status.ct_vmid = None;
        status.created = false;
        status.config_bumped_generation = None;
    }
    if status.fallback_vmid == Some(vmid) {
        status.fallback_vmid = None;
    }
    status.create_intent_since.remove(&vmid);
    status.unproven_since.remove(&vmid);
    status.pending_create_vmids = saved.pending_create_vmids;
    status.removals.remove(&vmid);
    tracing::warn!(gateway_id = %id, vmid, "quarantined gateway VMID");
    Ok(())
}

fn slot_changed() -> Outcome {
    named_wait("R7 gateway VMID state changed", RECHECK)
}

fn db_failed(error: impl std::fmt::Display) -> Outcome {
    Outcome::Failed(database_error(error))
}
