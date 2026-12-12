//! Clone a snapshot into the destination reserved at admission.

use super::*;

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
                return Ok(wait("the snapshot clone is still locked", TASK_WAIT_AFTER));
            }
            row::set_task_upid(&ctx.pool, row.id, None).await?;
            row.status.pve_task_upid = None;
            return self.cloned(ctx, r, row, now, true).await;
        }
        if let Some(upid) = &row.status.pve_task_upid {
            match ctx.pve.wait_task(&Upid::parse(upid)?, TASK_WAIT).await {
                Ok(()) => {}
                Err(pve_client::Error::TaskTimeout { .. }) => {
                    return Ok(wait("the snapshot clone is still running", TASK_WAIT_AFTER));
                }
                Err(error) => return Err(error.into()),
            }
        }
        if row.status.pve_task_upid.is_some()
            || ctx.pve.vmid_occupancy(row.status.vmid).await? == pve_client::VmidOccupancy::Occupied
        {
            // PVE adds the clone to the pool at the end of the task.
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
        let req = CloneRequest {
            source_vmid,
            new_vmid: row.status.vmid,
            name: Some(row.name.clone()),
            target_node: Some(node),
            storage: Some(storage),
        };
        match ctx.pve.clone_snapshot(&req, &name, source_id, row.id).await {
            Ok(Some(upid)) => row::set_task_upid(&ctx.pool, row.id, Some(upid.as_str())).await?,
            Ok(None) => {}
            Err(
                pve_client::Error::Transport(_)
                | pve_client::Error::Decode(_)
                | pve_client::Error::InvalidUpid(_),
            ) => {
                return Ok(wait(
                    "checking the VMID after an uncertain clone response",
                    VISIBLE_POLL,
                ));
            }
            Err(error) => return Err(error.into()),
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
