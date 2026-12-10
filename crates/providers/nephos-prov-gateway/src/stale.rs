//! Reserves fresh gateway VMIDs on moves and cleans up the old reservations.

use std::time::{Duration, Instant};

use nephos_core::provider::{Outcome, UserError};
use nephos_ipam::{DEFAULT_VMID_MIN, VmidPurpose, allocate_vmid_in, release_vmid_in};
use nephos_store::gateways;
use pve_client::{Error as PveError, Upid};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::provider::{database_error, lock_project_for_vmid};
use crate::steps::{removable_state, remove_unlocked};
use crate::task::{Completion, TaskKind, poll_checkpoint, pve_call_failed};
use crate::{GatewayCtx, GatewayStatus, creation};

/// Records the old placement and allocates a fresh ID in the placement transaction.
/// With an occupied stale slot, the move continues to use the current ID.
pub(crate) async fn reserve_move_vmid(
    conn: &mut PgConnection,
    id: Uuid,
    old_host: Uuid,
    vmid: i32,
) -> Result<(i32, Option<i32>), UserError> {
    let saved = sqlx::query(
        "update vpc_gateways set stale_ct_vmid = ct_vmid,
                stale_node = (select pve_node from hosts where id = $2)
         where id = $1 and stale_ct_vmid is null",
    )
    .bind(id)
    .bind(old_host)
    .execute(&mut *conn)
    .await
    .map_err(database_error)?;
    if saved.rows_affected() == 0 {
        return Ok((vmid, None));
    }
    let new_vmid = allocate_gateway_vmid(conn).await?;
    sqlx::query("update vpc_gateways set ct_vmid = $2 where id = $1")
        .bind(id)
        .bind(new_vmid)
        .execute(conn)
        .await
        .map_err(database_error)?;
    Ok((new_vmid, Some(vmid)))
}

pub(crate) async fn allocate_gateway_vmid(conn: &mut PgConnection) -> Result<i32, UserError> {
    let min: Option<i32> =
        sqlx::query_scalar("select vmid_min from proxmox_connections order by id limit 1")
            .fetch_optional(&mut *conn)
            .await
            .map_err(database_error)?;
    allocate_vmid_in(
        conn,
        VmidPurpose::Gateway,
        min.unwrap_or(DEFAULT_VMID_MIN).max(DEFAULT_VMID_MIN),
    )
    .await
    .map_err(database_error)
}

#[derive(Clone, Copy)]
pub(crate) enum CleanupMode {
    Reconcile,
    Delete,
}

impl CleanupMode {
    fn defer(self) -> Result<(), Outcome> {
        match self {
            Self::Reconcile => Ok(()),
            Self::Delete => Err(old_host_unreachable()),
        }
    }

    fn defer_create(self) -> Result<(), Outcome> {
        match self {
            Self::Reconcile => Ok(()),
            Self::Delete => Err(creation::unresolved_create()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize, utoipa::ToSchema)]
pub(crate) struct StaleTask {
    vmid: i32,
    upid: String,
}

/// The saved status can predate a committed move. Attach its task to the
/// reservation for the VMID it was started with.
pub(crate) fn transfer_task(status: &mut GatewayStatus, stale: Option<i32>) {
    if let Some(vmid) = stale
        && status.ct_vmid == Some(vmid as u32)
        && let Some(upid) = status.task.take()
        && TaskKind::of(&upid) != TaskKind::Download
    {
        status.stale_task = Some(StaleTask { vmid, upid });
    }
}

pub(crate) fn old_host_unreachable() -> Outcome {
    Outcome::Wait(
        "old gateway host unreachable".into(),
        Duration::from_secs(30),
    )
}

/// Finds and removes only the stored stale container. Reconcile can proceed
/// while its old host is unavailable, whereas delete must retain the reservation.
pub(crate) async fn clean_stale(
    ctx: &GatewayCtx,
    id: Uuid,
    status: &mut GatewayStatus,
    deadline: Instant,
    mode: CleanupMode,
) -> Result<(), Outcome> {
    let stale: Option<(i32, String)> = sqlx::query_as(
        "select stale_ct_vmid, stale_node from vpc_gateways
         where id = $1 and stale_ct_vmid is not null",
    )
    .bind(id)
    .fetch_optional(&ctx.pool)
    .await
    .map_err(|error| Outcome::Failed(database_error(error)))?;
    let checkpoint = status.stale_task.take();
    let Some(stale) = stale else {
        return Ok(());
    };
    let vmid = stale.0;
    let mut checkpoint = checkpoint
        .filter(|task| task.vmid == vmid)
        .map(|task| task.upid);
    // A placement from before intent tracking can have lost a create response.
    if checkpoint.is_none() && status.pending_create_vmids.is_none() {
        status.pending_create_vmids = Some(vec![vmid as u32]);
    }
    let result = finish_cleanup(ctx, id, status, stale, &mut checkpoint, deadline, mode).await;
    status.stale_task = checkpoint.map(|upid| StaleTask { vmid, upid });
    result
}

async fn finish_cleanup(
    ctx: &GatewayCtx,
    id: Uuid,
    status: &mut GatewayStatus,
    (vmid, node): (i32, String),
    checkpoint: &mut Option<String>,
    deadline: Instant,
    mode: CleanupMode,
) -> Result<(), Outcome> {
    let ct = vmid as u32;
    let mut found = ctx.pve.find_lxc(ct).await;
    if let Some(task) = checkpoint.as_deref()
        && (TaskKind::of(task).can_create_container() || matches!(&found, Ok(Some(_))))
    {
        let kind = TaskKind::of(task);
        let creation = kind.can_create_container();
        let upid = match Upid::parse(task) {
            Ok(upid) => upid,
            Err(_) if creation => return mode.defer_create(),
            Err(error) => return Err(pve_call_failed("parse the stale gateway task", error)),
        };
        if !old_host_is_healthy(&ctx.pool, upid.node())
            .await
            .map_err(Outcome::Failed)?
        {
            return mode.defer();
        }
        match poll_checkpoint(ctx.pve.as_ref(), checkpoint, deadline).await {
            Err(_) if creation => return mode.defer_create(),
            Err(outcome) => return Err(outcome),
            Ok(Completion::Finished(Some(error))) if kind.is_removal() => {
                return Err(Outcome::Failed(error));
            }
            Ok(Completion::Finished(_)) => {
                if creation {
                    creation::confirm(&ctx.pool, id, status, ct).await?;
                }
                found = ctx.pve.find_lxc(ct).await;
            }
            Ok(Completion::Missing) if creation => {
                // A guarded, unlocked container can still prove the create ended.
                if !matches!(found, Ok(Some(_))) {
                    return mode.defer_create();
                }
            }
            Ok(Completion::Missing) => {
                *checkpoint = None;
                found = ctx.pve.find_lxc(ct).await;
            }
        }
    }
    let lxc = match found {
        Ok(None) if creation::unresolved(status, ct) => return mode.defer_create(),
        Ok(None) => {
            release_stale(&ctx.pool, id, vmid)
                .await
                .map_err(Outcome::Failed)?;
            *checkpoint = None;
            return Ok(());
        }
        Ok(Some(lxc)) => lxc,
        Err(error) => {
            let unresolved = creation::unresolved(status, ct)
                || checkpoint
                    .as_deref()
                    .is_some_and(|task| TaskKind::of(task).can_create_container());
            return defer_lookup_error(&ctx.pool, &node, mode, unresolved, error).await;
        }
    };
    if !old_host_is_healthy(&ctx.pool, &lxc.node)
        .await
        .map_err(Outcome::Failed)?
    {
        return mode.defer();
    }
    let state = match removable_state(ctx, ct).await {
        Ok(state) => state,
        Err(Outcome::Wait(..)) if creation::unresolved(status, ct) || checkpoint.is_some() => {
            return mode.defer_create();
        }
        Err(outcome) => return Err(outcome),
    };
    creation::confirm(&ctx.pool, id, status, ct).await?;
    *checkpoint = None;
    remove_unlocked(ctx, checkpoint, ct, &state, deadline).await?;
    // A task log that disappears is inconclusive. The guarded lookup must
    // confirm the container is gone before the number can be reused.
    match ctx.pve.find_lxc(ct).await {
        Ok(None) => release_stale(&ctx.pool, id, vmid)
            .await
            .map_err(Outcome::Failed),
        Ok(Some(_)) => Err(Outcome::Wait(
            "waiting for the stale gateway container to disappear".into(),
            Duration::from_secs(5),
        )),
        Err(error) => defer_lookup_error(&ctx.pool, &lxc.node, mode, false, error).await,
    }
}

async fn defer_lookup_error(
    pool: &PgPool,
    node: &str,
    mode: CleanupMode,
    unresolved: bool,
    error: PveError,
) -> Result<(), Outcome> {
    tracing::warn!(%error, %node, "stale gateway container lookup was inconclusive");
    if matches!(mode, CleanupMode::Reconcile) {
        return Ok(());
    }
    if !old_host_is_healthy(pool, node)
        .await
        .map_err(Outcome::Failed)?
    {
        return mode.defer();
    }
    if unresolved {
        return mode.defer_create();
    }
    Err(Outcome::Wait(
        "waiting to confirm the stale gateway container state".into(),
        Duration::from_secs(30),
    ))
}

async fn old_host_is_healthy(pool: &PgPool, node: &str) -> Result<bool, UserError> {
    let old_host: Option<Uuid> = sqlx::query_scalar("select id from hosts where pve_node = $1")
        .bind(node)
        .fetch_optional(pool)
        .await
        .map_err(database_error)?;
    let Some(host) = old_host else {
        return Ok(false);
    };
    gateways::host_is_healthy(pool, host)
        .await
        .map_err(database_error)
}

async fn release_stale(pool: &PgPool, id: Uuid, vmid: i32) -> Result<(), UserError> {
    let mut tx = pool.begin().await.map_err(database_error)?;
    lock_project_for_vmid(&mut tx, id).await?;
    let cleared = sqlx::query(
        "update vpc_gateways set stale_ct_vmid = null, stale_node = null
         where id = $1 and stale_ct_vmid = $2",
    )
    .bind(id)
    .bind(vmid)
    .execute(&mut *tx)
    .await
    .map_err(database_error)?;
    if cleared.rows_affected() > 0 {
        release_vmid_in(&mut tx, vmid)
            .await
            .map_err(database_error)?;
    }
    tx.commit().await.map_err(database_error)
}
