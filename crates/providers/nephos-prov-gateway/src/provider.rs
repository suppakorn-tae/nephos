//! Gateway reconciliation: allocate, place and prepare the node-local template.

use std::fmt::Display;
use std::time::Duration;

use async_trait::async_trait;
use nephos_core::provider::{Outcome, Provider, UserError, ValidationFailure};
use nephos_core::resource::{Phase, Resource};
use nephos_ipam::{DEFAULT_VMID_MIN, VmidPurpose, allocate_vmid_in, release_vmid_in};
use nephos_store::gateways;
use pve_client::{Error as PveError, Upid};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::{
    GatewayCtx, GatewayProvider, GatewaySpec, GatewayStatus, TEMPLATE_PREFIX, TEMPLATE_STORAGE,
};

#[async_trait]
impl Provider for GatewayProvider {
    const KIND: &'static str = "gateway";
    type Spec = GatewaySpec;
    type Status = GatewayStatus;
    type Ctx = GatewayCtx;

    async fn validate(
        &self,
        _ctx: &GatewayCtx,
        _new: &GatewaySpec,
        _old: Option<&GatewaySpec>,
    ) -> Result<(), ValidationFailure> {
        Ok(())
    }

    async fn reconcile(
        &self,
        ctx: &GatewayCtx,
        r: &mut Resource<GatewaySpec, GatewayStatus>,
    ) -> Outcome {
        let placement = match allocate_and_place(&ctx.pool, r.id.as_uuid(), &mut r.status).await {
            Ok(Placement::Deleting) => {
                return Outcome::Wait(
                    "gateway deletion is in progress".into(),
                    Duration::from_secs(5),
                );
            }
            Ok(placement) => placement,
            Err(error) => return Outcome::Failed(error),
        };
        r.phase = Phase::Provisioning;
        r.clear_error();
        let Placement::Placed(node) = placement else {
            return Outcome::Wait(
                "no healthy host for the gateway".into(),
                Duration::from_secs(30),
            );
        };

        if let Some(task) = &r.status.task {
            let upid = match Upid::parse(task) {
                Ok(upid) => upid,
                Err(error) => {
                    return Outcome::Failed(pve_error("invalid gateway template task", error));
                }
            };
            match ctx.pve.task_state(&upid).await {
                Ok(state) if state.status != "stopped" => return template_wait(),
                Ok(state) => {
                    r.status.task = None;
                    let exit = state
                        .exitstatus
                        .as_deref()
                        .unwrap_or("no exit status reported");
                    if exit != "OK" && !exit.starts_with("WARNINGS") {
                        return Outcome::Failed(UserError::new(
                            format!("gateway template download failed: {exit}"),
                            Some("check the appliance download in Proxmox and retry".into()),
                        ));
                    }
                }
                Err(PveError::Api {
                    status: 400,
                    message,
                }) if message.contains(r#""upid":"no such task""#) => {
                    // Proxmox reports a missing task log as an UPID parameter error.
                    // Ensuring the template below checks storage before starting a download.
                    r.status.task = None;
                }
                Err(error) if transient_pve_error(&error) => {
                    tracing::warn!(%error, %upid, "could not check gateway template download");
                    return template_wait();
                }
                Err(
                    error @ PveError::Api {
                        status: 401 | 403, ..
                    },
                ) => {
                    return Outcome::Failed(pve_error(
                        "Proxmox denied access to the gateway template task",
                        error,
                    ));
                }
                Err(error) => {
                    return Outcome::Failed(pve_error(
                        "could not read the Proxmox gateway template task",
                        error,
                    ));
                }
            }
        }

        if r.status.template.is_none() {
            match ctx
                .pve
                .ensure_appliance(&node, TEMPLATE_STORAGE, TEMPLATE_PREFIX)
                .await
            {
                Ok((_, Some(upid))) => {
                    r.status.task = Some(upid.to_string());
                    return template_wait();
                }
                Ok((volid, None)) => r.status.template = Some(volid),
                Err(error) if transient_pve_error(&error) => {
                    tracing::warn!(%error, %node, "temporarily unable to ensure gateway template");
                    return Outcome::Wait(
                        "waiting for Proxmox appliance storage".into(),
                        Duration::from_secs(30),
                    );
                }
                Err(error) => {
                    return Outcome::Failed(pve_error(
                        "could not ensure the gateway template",
                        error,
                    ));
                }
            }
        }

        // TODO(#251): Create and start the gateway container.
        Outcome::Wait(
            "gateway container: next issue".into(),
            Duration::from_secs(60),
        )
    }

    async fn delete(
        &self,
        ctx: &GatewayCtx,
        r: &mut Resource<GatewaySpec, GatewayStatus>,
    ) -> Outcome {
        match mark_deleting_and_release_vmid(&ctx.pool, r.id.as_uuid()).await {
            Ok(Deletion::Released) => {
                r.status.ct_vmid = None;
                Outcome::Done
            }
            Ok(Deletion::ProjectDeleting) => Outcome::Wait(
                "project deletion is in progress".into(),
                Duration::from_secs(5),
            ),
            Err(error) => Outcome::Failed(error),
        }
    }
}

enum Placement {
    Deleting,
    NoHealthyHost,
    Placed(String),
}

async fn allocate_and_place(
    pool: &PgPool,
    id: Uuid,
    status: &mut GatewayStatus,
) -> Result<Placement, UserError> {
    let mut tx = pool.begin().await.map_err(database_error)?;
    if lock_project_for_vmid(&mut tx, id).await? {
        tx.commit().await.map_err(database_error)?;
        return Ok(Placement::Deleting);
    }

    // Serialize allocation and placement for this gateway. Do not hold this
    // lock while calling Proxmox.
    let (ct_vmid, host_id): (Option<i32>, Option<Uuid>) =
        sqlx::query_as("select ct_vmid, host_id from vpc_gateways where id = $1 for update")
            .bind(id)
            .fetch_one(&mut *tx)
            .await
            .map_err(database_error)?;

    // Read the resource in a fresh snapshot after taking the subtype lock.
    // A concurrent recursive delete can commit its marker while we wait for it.
    let deleting: bool =
        sqlx::query_scalar("select deleting_at is not null from resources where id = $1")
            .bind(id)
            .fetch_one(&mut *tx)
            .await
            .map_err(database_error)?;
    if deleting {
        tx.commit().await.map_err(database_error)?;
        return Ok(Placement::Deleting);
    }

    let vmid = if let Some(vmid) = ct_vmid {
        vmid
    } else {
        let min: Option<i32> =
            sqlx::query_scalar("select vmid_min from proxmox_connections order by id limit 1")
                .fetch_optional(&mut *tx)
                .await
                .map_err(database_error)?;
        let vmid = allocate_vmid_in(
            &mut tx,
            VmidPurpose::Gateway,
            min.unwrap_or(DEFAULT_VMID_MIN).max(DEFAULT_VMID_MIN),
        )
        .await
        .map_err(database_error)?;
        sqlx::query("update vpc_gateways set ct_vmid = $2 where id = $1 and ct_vmid is null")
            .bind(id)
            .bind(vmid)
            .execute(&mut *tx)
            .await
            .map_err(database_error)?;
        vmid
    };

    let (node, reassigned) = if let Some(host_id) = host_id
        && gateways::host_is_healthy(&mut *tx, host_id)
            .await
            .map_err(database_error)?
    {
        let node = sqlx::query_scalar("select pve_node from hosts where id = $1")
            .bind(host_id)
            .fetch_one(&mut *tx)
            .await
            .map_err(database_error)?;
        (Some(node), false)
    } else if let Some((picked_host, node)) = gateways::pick_host(&mut *tx)
        .await
        .map_err(database_error)?
    {
        let change = sqlx::query(
            "update vpc_gateways set host_id = $2 where id = $1 and host_id is distinct from $2",
        )
        .bind(id)
        .bind(picked_host)
        .execute(&mut *tx)
        .await
        .map_err(database_error)?;
        (Some(node), change.rows_affected() > 0)
    } else {
        (None, false)
    };

    tx.commit().await.map_err(database_error)?;
    status.ct_vmid = Some(vmid as u32);
    if let Some(node) = &node
        && (reassigned || status.node.as_ref() != Some(node))
    {
        // The database may already record a move whose status has not yet
        // been checkpointed. The old node's template and task are unusable.
        status.node = Some(node.clone());
        status.template = None;
        status.task = None;
    }
    Ok(node.map_or(Placement::NoHealthyHost, Placement::Placed))
}

enum Deletion {
    Released,
    ProjectDeleting,
}

async fn mark_deleting_and_release_vmid(pool: &PgPool, id: Uuid) -> Result<Deletion, UserError> {
    let mut tx = pool.begin().await.map_err(database_error)?;
    if lock_project_for_vmid(&mut tx, id).await? {
        // The project cascade releases the captured VMID by number. Keep
        // the reference until the cascade removes it and frees the number.
        tx.commit().await.map_err(database_error)?;
        return Ok(Deletion::ProjectDeleting);
    }

    // Recursive deletion may only mark the engine's in-memory resource.
    // Persist the marker with the release, locking the resource before its
    // subtype to follow the order used when the rows are deleted.
    sqlx::query(
        "update resources set phase = 'deleting', deleting_at = now(), updated_at = now()
         where id = $1 and deleting_at is null",
    )
    .bind(id)
    .execute(&mut *tx)
    .await
    .map_err(database_error)?;
    let vmid: Option<Option<i32>> =
        sqlx::query_scalar("select ct_vmid from vpc_gateways where id = $1 for update")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(database_error)?;
    if let Some(Some(vmid)) = vmid {
        // Clear the foreign key before removing the allocation.
        sqlx::query("update vpc_gateways set ct_vmid = null where id = $1")
            .bind(id)
            .execute(&mut *tx)
            .await
            .map_err(database_error)?;
        release_vmid_in(&mut tx, vmid)
            .await
            .map_err(database_error)?;
    }
    tx.commit().await.map_err(database_error)?;
    Ok(Deletion::Released)
}

async fn lock_project_for_vmid(conn: &mut PgConnection, id: Uuid) -> Result<bool, UserError> {
    // The cascade marks the project before collecting its VMIDs. This
    // shared lock makes each reservation or release commit before that
    // marker, or see the marker and leave the VMID to the cascade.
    let deleting: Option<bool> = sqlx::query_scalar(
        "select p.deleting_at is not null
         from projects p join resources r on r.project_id = p.id
         where r.id = $1 for share of p",
    )
    .bind(id)
    .fetch_optional(conn)
    .await
    .map_err(database_error)?;
    // If the gateway row is already gone, deletion can complete as a no-op.
    Ok(deleting.unwrap_or(false))
}

fn template_wait() -> Outcome {
    Outcome::Wait("template download".into(), Duration::from_secs(5))
}

fn transient_pve_error(error: &PveError) -> bool {
    matches!(
        error,
        PveError::Transport(_)
            | PveError::Api {
                status: 408 | 429 | 500..=599,
                ..
            }
    )
}

fn database_error(error: impl Display) -> UserError {
    tracing::warn!(%error, "gateway database operation failed");
    UserError::new(
        "could not update the gateway allocation",
        Some("check database connectivity and retry".into()),
    )
}

fn pve_error(reason: &str, error: PveError) -> UserError {
    tracing::warn!(%error, %reason, "gateway Proxmox operation failed");
    UserError::new(
        reason,
        Some("check the Proxmox connection and appliance storage".into()),
    )
}
