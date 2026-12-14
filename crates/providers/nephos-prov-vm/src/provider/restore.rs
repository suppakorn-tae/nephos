//! Clone a snapshot into the destination reserved at admission.

use super::*;

/// The submission has a bounded window to appear in the task list.
const RECOVERY_WINDOW: time::Duration = time::Duration::minutes(2);

#[derive(sqlx::FromRow)]
pub(crate) struct RestoreAttempt {
    submitted_at: OffsetDateTime,
    source_vmid: i32,
    node: String,
    storage: String,
}

impl RestoreAttempt {
    pub(crate) async fn load<'e>(db: impl sqlx::PgExecutor<'e>, id: Uuid) -> Result<Option<Self>> {
        Ok(sqlx::query_as(
            "select v.restore_clone_submitted_at as submitted_at,
                    v.restore_clone_source_vmid as source_vmid, h.pve_node as node,
                    st.pve_storage as storage
             from virtual_machines v join hosts h on h.id = v.host_id
             join host_storages st on st.id = v.boot_storage_id
             where v.id = $1 and v.restore_clone_submitted_at is not null",
        )
        .bind(id)
        .fetch_optional(db)
        .await?)
    }

    fn source_vmid(&self) -> Result<u32> {
        u32::try_from(self.source_vmid)
            .map_err(|_| Error::SnapshotRestore("invalid submitted clone source VMID"))
    }

    pub(crate) async fn recover(&self, ctx: &VmCtx, target: u32) -> Result<Option<Upid>> {
        Ok(ctx
            .pve
            .recover_snapshot_clone_task(
                &self.node,
                self.source_vmid()?,
                target,
                // PVE reports whole seconds on its own UTC clock.
                self.submitted_at.unix_timestamp().saturating_sub(5),
                (self.submitted_at + RECOVERY_WINDOW).unix_timestamp(),
            )
            .await?)
    }

    pub(crate) async fn may_still_be_running(
        &self,
        ctx: &VmCtx,
        now: OffsetDateTime,
    ) -> Result<bool> {
        Ok(now - self.submitted_at < RECOVERY_WINDOW
            || ctx
                .pve
                .node_has_active_tasks(&self.node, self.source_vmid()?)
                .await?)
    }

    pub(crate) async fn reclaim_guest(
        &self,
        ctx: &VmCtx,
        target: u32,
        destination: Uuid,
    ) -> Result<Option<Upid>> {
        ctx.pve
            .reclaim_snapshot_clone(&self.node, self.source_vmid()?, target, destination)
            .await
            .map_err(recovery_error)
    }

    pub(crate) async fn free_disk(&self, ctx: &VmCtx, target: u32) -> Result<Option<Upid>> {
        ctx.pve
            .free_snapshot_clone_disk(&self.node, &self.storage, target)
            .await
            .map_err(recovery_error)
    }
}

fn recovery_error(error: pve_client::Error) -> Error {
    match error {
        pve_client::Error::Locked { vmid, .. } => Error::ActiveDeleteTask(vmid),
        error => error.into(),
    }
}

impl VmProvider {
    pub(super) async fn step_restore_clone(
        &self,
        ctx: &VmCtx,
        r: &mut Resource<VmSpec, VmStatus>,
        row: &mut VmRow,
        snapshot: Uuid,
        now: OffsetDateTime,
    ) -> Result<Outcome> {
        if let Some(vm) = ctx.pve.find_snapshot_clone(row.status.vmid, row.id).await? {
            if vm.config.contains_key("lock") {
                if let Some(attempt) = RestoreAttempt::load(&ctx.pool, row.id).await?
                    && !attempt.may_still_be_running(ctx, now).await?
                    && !ctx
                        .pve
                        .node_has_active_vm_mutations(&vm.node, vm.vmid)
                        .await?
                {
                    return Err(Error::SnapshotRestore("the snapshot clone remained locked"));
                }
                return Ok(wait("the snapshot clone is still locked", TASK_WAIT_AFTER));
            }
            row::set_task_upid(&ctx.pool, row.id, None).await?;
            row.status.pve_task_upid = None;
            return self.cloned(ctx, r, row, now, true).await;
        }
        if let Some(upid) = &row.status.pve_task_upid {
            if matches!(upid.split(':').nth(5), Some("imgdel" | "qmdestroy")) {
                return Err(Error::SnapshotRestore(
                    "cleaning up a failed snapshot clone",
                ));
            }
            match ctx.pve.wait_task(&Upid::parse(upid)?, TASK_WAIT).await {
                Ok(()) => {
                    if let Some(attempt) = RestoreAttempt::load(&ctx.pool, row.id).await?
                        && !attempt.may_still_be_running(ctx, now).await?
                        && ctx.pve.vmid_occupancy(row.status.vmid).await?
                            == pve_client::VmidOccupancy::Occupied
                    {
                        return Err(Error::SnapshotRestore(
                            "the finished snapshot clone is outside the pool",
                        ));
                    }
                    return Ok(wait(
                        "the snapshot clone is not visible in the pool",
                        VISIBLE_POLL,
                    ));
                }
                Err(pve_client::Error::TaskTimeout { .. }) => {
                    return Ok(wait("the snapshot clone is still running", TASK_WAIT_AFTER));
                }
                Err(error) => return Err(error.into()),
            }
        }
        if let Some(attempt) = RestoreAttempt::load(&ctx.pool, row.id).await? {
            if let Some(upid) = attempt.recover(ctx, row.status.vmid).await? {
                row::set_task_upid(&ctx.pool, row.id, Some(upid.as_str())).await?;
            } else if !attempt.may_still_be_running(ctx, now).await? {
                return Err(Error::SnapshotRestore(
                    "no task was found for the submitted snapshot clone",
                ));
            }
            return Ok(wait(
                "recovering the submitted snapshot clone",
                VISIBLE_POLL,
            ));
        }
        if ctx.pve.vmid_occupancy(row.status.vmid).await? == pve_client::VmidOccupancy::Occupied {
            return Ok(wait(
                "the snapshot clone is not visible in the pool",
                VISIBLE_POLL,
            ));
        }

        let (source_id, vmid, name, node, storage): (Uuid, i32, String, String, String) =
            sqlx::query_as(
                "select v.id, v.vmid, s.pve_name, h.pve_node, st.pve_storage
                 from snapshots s join virtual_machines v on v.id = s.vm_id
                 join resources r on r.id = v.id
                 join hosts h on h.id = $3 join host_storages st on st.id = $4
                 where s.id = $1 and r.project_id = $2 and r.deleting_at is null
                   and v.host_id = h.id",
            )
            .bind(snapshot)
            .bind(row.spec.project_id.as_uuid())
            .bind(row.status.host_id)
            .bind(row.status.boot_storage_id)
            .fetch_optional(&ctx.pool)
            .await?
            .ok_or(Error::SnapshotRestore(
                "the source snapshot or its placement changed",
            ))?;
        let source_vmid =
            u32::try_from(vmid).map_err(|_| Error::SnapshotRestore("invalid source VMID"))?;
        if ctx.pve.node_has_active_tasks(&node, source_vmid).await? {
            return Ok(wait(
                "the snapshot source has an active Proxmox task",
                TASK_WAIT_AFTER,
            ));
        }
        let config =
            ctx.pve
                .snapshot_config(source_vmid, &name)
                .await
                .map_err(|error| match error {
                    pve_client::Error::Api {
                        status: 400 | 404 | 500,
                        ..
                    } => Error::SnapshotRestore("the source snapshot configuration is unavailable"),
                    other => other.into(),
                })?;
        check_snapshot(ctx, row, source_id, source_vmid, config)?;
        ctx.pve
            .check_snapshot_clone_target(&node, &storage, row.status.vmid)
            .await?;
        let req = CloneRequest {
            source_vmid,
            new_vmid: row.status.vmid,
            name: Some(row.name.clone()),
            target_node: Some(node),
            storage: Some(storage),
        };
        let claimed = sqlx::query(
            "update virtual_machines
             set restore_clone_submitted_at = clock_timestamp(), restore_clone_source_vmid = $2
             where id = $1 and restore_clone_submitted_at is null",
        )
        .bind(row.id)
        .bind(vmid)
        .execute(&ctx.pool)
        .await?;
        if claimed.rows_affected() == 1 {
            match ctx.pve.clone_snapshot(&req, &name, source_id, row.id).await {
                Ok(Some(upid)) => {
                    row::set_task_upid(&ctx.pool, row.id, Some(upid.as_str())).await?
                }
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(%error, "recovering an uncertain snapshot clone submission");
                }
            }
        }
        Ok(wait("waiting for the snapshot clone", VISIBLE_POLL))
    }
}

pub(super) async fn source_host(pool: &sqlx::PgPool, row: &VmRow, snapshot: Uuid) -> Result<Uuid> {
    sqlx::query_scalar(
        "select v.host_id from snapshots s join virtual_machines v on v.id = s.vm_id
         join resources r on r.id = v.id where s.id = $1 and r.project_id = $2
         and r.deleting_at is null and v.host_id is not null",
    )
    .bind(snapshot)
    .bind(row.spec.project_id.as_uuid())
    .fetch_optional(pool)
    .await?
    .ok_or(Error::SnapshotRestore(
        "the source snapshot or its placement changed",
    ))
}

fn check_snapshot(
    ctx: &VmCtx,
    row: &VmRow,
    source: Uuid,
    vmid: u32,
    config: std::collections::BTreeMap<String, serde_json::Value>,
) -> Result<()> {
    let snapshot = Vm {
        vmid,
        node: String::new(),
        tags: String::new(),
        config,
    };
    let unsupported = Error::SnapshotRestore(
        "restore requires a managed boot disk, cloud-init, and no extra devices in the snapshot",
    );
    ctx.pve
        .guard()
        .check_tag(vmid, &snapshot.config_str("tags").unwrap_or_default())
        .map_err(pve_client::Error::from)?;
    if snapshot.config_str("description").as_deref() != Some(&format!("nephos-uid-{source}"))
        || snapshot.config.keys().any(|key| {
            [
                "net", "scsi", "virtio", "ide", "sata", "hostpci", "usb", "virtiofs", "parallel",
                "serial", "ipconfig",
            ]
            .iter()
            .any(|prefix| {
                key.strip_prefix(prefix)
                    .is_some_and(|suffix| suffix.starts_with(|c: char| c.is_ascii_digit()))
            }) && !matches!(
                key.as_str(),
                "net0" | "scsi0" | "ide2" | "serial0" | "ipconfig0"
            )
        })
        || [
            "args",
            "hookscript",
            "cicustom",
            "tpmstate0",
            "efidisk0",
            "ivshmem",
        ]
        .iter()
        .any(|key| snapshot.config.contains_key(*key))
        || snapshot
            .config_str("onboot")
            .is_some_and(|v| !matches!(v.as_str(), "0" | "false"))
        || snapshot
            .config_str("serial0")
            .is_some_and(|v| v != "socket")
        || !snapshot
            .config_str("ide2")
            .is_some_and(|drive| drive.contains("cloudinit"))
    {
        return Err(unsupported);
    }
    let fits = |key, max| {
        snapshot
            .config_str(key)
            .and_then(|value| {
                value
                    .strip_prefix("current=")
                    .unwrap_or(&value)
                    .parse::<u64>()
                    .ok()
            })
            .is_some_and(|value| (1..=max).contains(&value))
    };
    let disk = snapshot.config_str("scsi0").ok_or(unsupported)?;
    if !disk
        .split(',')
        .next()
        .and_then(|volume| volume.split_once(':'))
        .is_some_and(|(_, name)| {
            name.rsplit('/')
                .next()
                .is_some_and(|file| file.starts_with(&format!("vm-{vmid}-disk-")))
        })
    {
        return Err(Error::SnapshotRestore(
            "the snapshot boot disk is not owned by the source VM",
        ));
    }
    let size = disk
        .split(',')
        .find_map(|part| part.strip_prefix("size="))
        .and_then(|size| size.strip_suffix('G'))
        .and_then(|size| size.parse::<u64>().ok());
    if !fits("cores", u64::from(row.spec.vcpu))
        || !fits("memory", row.spec.memory_mib)
        || snapshot.config.contains_key("sockets") && !fits("sockets", 1)
        || size != Some(row.spec.boot_disk_gib)
    {
        return Err(Error::SnapshotRestore(
            "the snapshot sizes do not fit the reservation",
        ));
    }
    Ok(())
}
