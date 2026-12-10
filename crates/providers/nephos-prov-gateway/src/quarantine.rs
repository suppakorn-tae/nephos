//! Settles unresolved create intents without releasing their VMIDs.

use std::time::Duration;

use nephos_core::provider::Outcome;
use pve_client::{Error as PveError, Lxc};
use sqlx::types::Json;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::provider::{database_error, lock_project_for_vmid};
use crate::task::{named_wait, preflight_failed};
use crate::teardown::Target;
use crate::{GatewayCtx, GatewayStatus, creation, teardown};

pub(crate) const INTENT_SETTLE: Duration = Duration::from_secs(600);
const RECHECK: Duration = Duration::from_secs(30);
const REASON: &str = "create outcome unknown after INTENT_SETTLE";

#[derive(
    Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize, utoipa::ToSchema,
)]
#[serde(transparent)]
#[schema(value_type = String, format = DateTime)]
pub(crate) struct IntentSince(#[serde(with = "time::serde::rfc3339")] pub(crate) OffsetDateTime);

pub(crate) async fn find_active(
    ctx: &GatewayCtx,
    id: Uuid,
    status: &mut GatewayStatus,
    vmid: u32,
) -> Result<Option<Lxc>, Outcome> {
    match ctx.pve.find_lxc(vmid).await {
        Ok(None) if !teardown::fallback_pending(status) => {
            settle_absent(ctx, id, status, vmid, Target::Active).await
        }
        Ok(found) => Ok(found),
        Err(PveError::Guard(_)) if teardown::fallback_pending(status) => {
            Err(teardown::awaiting_proof())
        }
        Err(error) => Err(preflight_failed("find the gateway container", error)),
    }
}

/// Recheck one absent slot. The caller has already obtained the first guarded absence.
pub(crate) async fn settle_absent(
    ctx: &GatewayCtx,
    id: Uuid,
    status: &mut GatewayStatus,
    vmid: u32,
    target: Target<'_>,
) -> Result<Option<Lxc>, Outcome> {
    if !creation::pending(status, vmid)
        || target
            .checkpoint(status, vmid)
            .as_deref()
            .is_some_and(creation::is_create_task)
        || status.removals.contains_key(&vmid)
    {
        return Ok(None);
    }

    let now = ctx.now();
    let since = if let Some(&since) = status.create_intent_since.get(&vmid) {
        since
    } else {
        let since = IntentSince(now);
        // Give legacy intents a durable start time on their first successful lookup.
        let key = vmid.to_string();
        let saved: Option<Json<IntentSince>> = sqlx::query_scalar(
            "update resources set status = jsonb_set(status, '{create_intent_since}',
                 jsonb_build_object($3::text, $4::jsonb)
                 || coalesce(status->'create_intent_since', '{}'::jsonb))
             where id = $1 and status->'pending_create_vmids' @> $2
             returning status #> array['create_intent_since', $3]",
        )
        .bind(id)
        .bind(Json([vmid]))
        .bind(&key)
        .bind(Json(since))
        .fetch_optional(&ctx.pool)
        .await
        .map_err(db_failed)?;
        let Some(Json(since)) = saved else {
            return Err(intent_changed());
        };
        status.create_intent_since.insert(vmid, since);
        since
    };

    let settles_at = since.0 + INTENT_SETTLE;
    if now < settles_at {
        let remaining = Duration::try_from(settles_at - now).unwrap_or(RECHECK);
        return Err(named_wait(
            format!("R4' settling until {settles_at}"),
            remaining.min(RECHECK),
        ));
    }

    let found = ctx
        .pve
        .find_lxc(vmid)
        .await
        .map_err(|error| preflight_failed("recheck gateway container absence", error))?;
    if found.is_none() {
        quarantine(ctx, id, status, vmid, target, since).await?;
    }
    Ok(found)
}

async fn quarantine(
    ctx: &GatewayCtx,
    id: Uuid,
    status: &mut GatewayStatus,
    vmid: u32,
    target: Target<'_>,
    since: IntentSince,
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
    let stored = if matches!(target, Target::Stale(_)) {
        stale
    } else {
        active
    };
    if stored != Some(vmid as i32) {
        return Err(intent_changed());
    }
    let saved: Json<GatewayStatus> =
        sqlx::query_scalar("select status from resources where id = $1 for update")
            .bind(id)
            .fetch_one(&mut *tx)
            .await
            .map_err(db_failed)?;
    let Json(mut saved) = saved;
    if saved.create_intent_since.get(&vmid) != Some(&since)
        || !creation::pending(&saved, vmid)
        || saved.removals.contains_key(&vmid)
        || (saved.ct_vmid == Some(vmid)
            && saved.task.as_deref().is_some_and(creation::is_create_task))
        || saved
            .stale_task
            .as_ref()
            .is_some_and(|task| task.vmid == vmid as i32 && creation::is_create_task(&task.upid))
    {
        return Err(intent_changed());
    }

    sqlx::query("insert into quarantined_vmids (vmid, gateway_id, reason) values ($1, $2, $3)")
        .bind(vmid as i32)
        .bind(id)
        .bind(REASON)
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
             ], null)) #- array['create_intent_since', $4] #- array['removals', $4],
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
    if !matches!(target, Target::Stale(_)) {
        status.ct_vmid = None;
        status.created = false;
        status.config_bumped_generation = None;
    }
    if status.fallback_vmid == Some(vmid) {
        status.fallback_vmid = None;
    }
    status.create_intent_since.remove(&vmid);
    status.pending_create_vmids = saved.pending_create_vmids;
    status.removals.remove(&vmid);
    tracing::warn!(gateway_id = %id, vmid, "quarantined gateway VMID");
    Ok(())
}

fn intent_changed() -> Outcome {
    named_wait("R4' gateway create intent changed", RECHECK)
}

fn db_failed(error: impl std::fmt::Display) -> Outcome {
    Outcome::Failed(database_error(error))
}
