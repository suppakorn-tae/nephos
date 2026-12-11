//! Selects and records gateway placement under host-before-gateway row locks.

use nephos_core::provider::UserError;
use nephos_store::gateways;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use super::{PlacementRow, database_error, lock_project_for_vmid};
use crate::{GatewayStatus, stale, task::TaskKind, teardown};

pub(super) enum Placement {
    Deleting,
    NoHealthyHost(u32),
    Placed(String, Uuid),
}

pub(super) async fn place(
    pool: &PgPool,
    id: Uuid,
    status: &mut GatewayStatus,
) -> Result<(Placement, Option<u32>), UserError> {
    let need_memory_mib = nephos_store::gateway_memory_mib(pool)
        .await
        .map_err(database_error)?;
    let overhead_mib = nephos_store::vm_memory_overhead_mib(pool)
        .await
        .map_err(database_error)?;
    let (mut tx, (mut vmid, host_id, mut stale_vmid), picked) = loop {
        let mut tx = pool.begin().await.map_err(database_error)?;
        if lock_project_for_vmid(&mut tx, id).await? {
            tx.commit().await.map_err(database_error)?;
            return Ok((Placement::Deleting, None));
        }

        let observed_host = sqlx::query_scalar("select host_id from vpc_gateways where id = $1")
            .bind(id)
            .fetch_one(&mut *tx)
            .await
            .map_err(database_error)?;
        let keep = live_host(&mut tx, observed_host).await?;
        // Lock at most one host per attempt. DHCP locks the host before taking
        // a shared lock on the gateway, so take the gateway lock second.
        let picked = if let Some(host) = keep {
            gateways::lock_host(&mut tx, host)
                .await
                .map_err(database_error)?
                .map(|node| (host, node))
        } else {
            gateways::pick_host(&mut tx, need_memory_mib, overhead_mib)
                .await
                .map_err(database_error)?
        };

        let row: PlacementRow = sqlx::query_as(
            "select ct_vmid, host_id, stale_ct_vmid from vpc_gateways where id = $1 for update",
        )
        .bind(id)
        .fetch_one(&mut *tx)
        .await
        .map_err(database_error)?;

        // Read the marker after taking the subtype lock, in case deletion began
        // while we waited.
        let deleting: bool =
            sqlx::query_scalar("select deleting_at is not null from resources where id = $1")
                .bind(id)
                .fetch_one(&mut *tx)
                .await
                .map_err(database_error)?;
        if deleting {
            tx.commit().await.map_err(database_error)?;
            return Ok((Placement::Deleting, None));
        }

        if row.1 == observed_host && live_host(&mut tx, observed_host).await? == keep {
            break (tx, row, picked);
        }
        // Release both locks before selecting again if the assignment or its
        // liveness changed while we waited.
        tx.rollback().await.map_err(database_error)?;
    };

    let reassigned = picked.as_ref().is_some_and(|(id, _)| Some(*id) != host_id);
    if let Some((picked_host, _)) = &picked
        && reassigned
    {
        sqlx::query("update vpc_gateways set host_id = $2 where id = $1")
            .bind(id)
            .bind(picked_host)
            .execute(&mut *tx)
            .await
            .map_err(database_error)?;
        if let Some(old_host) = host_id
            && let Some(old_vmid) = vmid
        {
            if stale::retire_active_vmid(&mut tx, id, old_host, old_vmid as u32).await? {
                (vmid, stale_vmid) = (None, Some(old_vmid));
            } else {
                teardown::mark_fallback(&mut *tx, id, old_vmid as u32)
                    .await
                    .map_err(database_error)?;
                status.fallback_vmid = Some(old_vmid as u32);
            }
        }
    }
    let placed = picked.map(|(host, node)| (node, host));

    tx.commit().await.map_err(database_error)?;
    stale::transfer_task(status, stale_vmid);
    let previous_vmid = status.ct_vmid;
    status.ct_vmid = vmid.map(|vmid| vmid as u32);
    if let Some((node, _)) = &placed
        && (reassigned || status.node.as_ref() != Some(node) || previous_vmid != status.ct_vmid)
    {
        // Reset the node-local state even when replaying a committed move.
        status.node = Some(node.clone());
        status.template = None;
        status.template_task = None;
        if previous_vmid != status.ct_vmid
            || status.task.as_deref().map(TaskKind::of) == Some(TaskKind::Download)
        {
            status.task = None;
        }
        status.config_bumped_generation = None;
        status.created = false;
    }
    Ok((
        placed.map_or(
            Placement::NoHealthyHost(need_memory_mib),
            |(node, host_id)| Placement::Placed(node, host_id),
        ),
        stale_vmid.map(|vmid| vmid as u32),
    ))
}

async fn live_host(conn: &mut PgConnection, host: Option<Uuid>) -> Result<Option<Uuid>, UserError> {
    if let Some(host) = host
        && gateways::host_is_alive(conn, host)
            .await
            .map_err(database_error)?
    {
        return Ok(Some(host));
    }
    Ok(None)
}
