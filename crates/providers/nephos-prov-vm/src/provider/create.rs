//! Create path: place, clone, configure.

use super::*;

impl VmProvider {
    // ---- step 1: place -----------------------------------------------------

    /// Chooses the host and storage (nephos-sched), reserves the address
    /// (nephos-ipam) and marks the placement with the derived MAC.
    pub(super) async fn step_place(
        &self,
        ctx: &VmCtx,
        r: &mut Resource<VmSpec, VmStatus>,
        row: &mut VmRow,
        now: OffsetDateTime,
    ) -> Result<Outcome> {
        let overhead_mib = nephos_store::vm_memory_overhead_mib(&ctx.pool).await?;
        let candidates = nephos_store::hosts::candidates(&ctx.pool, overhead_mib).await?;
        let req = nephos_sched::Request {
            vcpu: row.spec.vcpu,
            memory_mib: i64::try_from(row.spec.memory_mib).map_err(|_| Error::BadRowValue {
                column: "memory_mib",
                value: "out of range".into(),
            })?,
            disk_bytes: i64::try_from(row.spec.boot_disk_gib).map_err(|_| Error::BadRowValue {
                column: "boot_disk_gib",
                value: "out of range".into(),
            })? * GIB,
            storage_class: row.spec.boot_storage_class_id,
            pinned_host: row.spec.pinned_host_id,
        };
        let placement =
            nephos_sched::place(&candidates, &req, nephos_sched::Thresholds::default())?;

        let mac = crate::mac::MacAddress::from_uuid(r.id.as_uuid());
        let marked = row::set_placement(
            &ctx.pool,
            r.id.as_uuid(),
            placement.host_id,
            placement.storage_id,
            &mac,
        )
        .await?;
        if !marked {
            // The placement landed between our reads (one worker per
            // resource makes this a crash echo, not a conflict): re-read.
            let Some(fresh) = row::load(&ctx.pool, r.id.as_uuid()).await? else {
                return Err(Error::RowMissing(r.id.as_uuid()));
            };
            *row = fresh;
            r.status = row.status.clone();
        }
        // The address is the gateway host's dnsmasq reservation: bump its
        // config version when this call allocated a new one (AD-06). A retry
        // keeps the held address (the row's), which changes nothing.
        let had_address = row.status.private_ip.is_some();
        let ip = nephos_ipam::allocate_vm_address(&ctx.pool, r.id.as_uuid()).await?;
        if !had_address {
            crate::gateway_bump::bump_gateway(&ctx.pool, row.spec.subnet_id).await;
        }
        row.status.host_id = Some(placement.host_id);
        row.status.boot_storage_id = Some(placement.storage_id);
        row.status.mac_address = mac.to_string();
        row.status.private_ip = Some(ip.to_string());
        r.status = row.status.clone();
        ensure_true(
            r,
            ConditionType::Placed,
            Some(format!("host={}", placement.host_id)),
            now,
        );
        debug!(
            host = %placement.host_id,
            storage = %placement.storage_id,
            %ip,
            "placed the VM"
        );
        Ok(Outcome::Progress(Step {
            seq: 0,
            name: "place",
            outcome: StepOutcome::Ok,
        }))
    }

    // ---- step 2: clone -----------------------------------------------------

    pub(super) async fn step_clone(
        &self,
        ctx: &VmCtx,
        r: &mut Resource<VmSpec, VmStatus>,
        row: &mut VmRow,
        now: OffsetDateTime,
    ) -> Result<Outcome> {
        // Checkpointed task first: after a crash, wait on the same UPID
        // instead of starting another clone (ARC-03, rule 3).
        if let Some(upid) = &row.status.pve_task_upid {
            match ctx.pve.wait_task(&Upid::parse(upid)?, TASK_WAIT).await {
                Ok(()) => {}
                Err(pve_client::Error::TaskTimeout { .. }) => {
                    return Ok(wait("the clone task is still running", TASK_WAIT_AFTER));
                }
                Err(e) => return Err(Error::Pve(e)),
            }
            row::set_task_upid(&ctx.pool, r.id.as_uuid(), None).await?;
            row.status.pve_task_upid = None;
            return self.cloned(ctx, r, row, now, false).await;
        }

        // Already there? Adopt: mark and move on.
        if ctx.pve.find_vm(row.status.vmid).await?.is_some() {
            return self.cloned(ctx, r, row, now, true).await;
        }

        let Some((template_vmid, storage)) = self.template_for(ctx, row).await? else {
            return Err(Error::NoTemplate);
        };
        let node: String = sqlx::query_scalar("select pve_node from hosts where id = $1")
            .bind(row.status.host_id)
            .fetch_one(&ctx.pool)
            .await
            .map_err(|_| {
                Error::Store(nephos_store::Error::Options("host row is gone".to_owned()))
            })?;
        let req = CloneRequest {
            source_vmid: template_vmid,
            new_vmid: row.status.vmid,
            name: Some(r.name.clone()),
            target_node: Some(node),
            storage: Some(storage),
        };
        match ctx.pve.clone_vm(&req).await {
            // Nothing to do: the VM appeared between our check and the call.
            Ok(None) => self.cloned(ctx, r, row, now, true).await,
            Ok(Some(upid)) => {
                let upid = upid.to_string();
                row::set_task_upid(&ctx.pool, r.id.as_uuid(), Some(&upid)).await?;
                row.status.pve_task_upid = Some(upid.clone());
                r.status = row.status.clone();
                match ctx.pve.wait_task(&Upid::parse(&upid)?, TASK_WAIT).await {
                    Ok(()) => {
                        row::set_task_upid(&ctx.pool, r.id.as_uuid(), None).await?;
                        row.status.pve_task_upid = None;
                        self.cloned(ctx, r, row, now, false).await
                    }
                    Err(pve_client::Error::TaskTimeout { .. }) => {
                        Ok(wait("the clone task is still running", TASK_WAIT_AFTER))
                    }
                    Err(e) => Err(Error::Pve(e)),
                }
            }
            // The clone may have started anyway (a racing retry): in that
            // case the VM shows up, so wait for it before giving up.
            Err(e) => {
                if wait_for_visible(ctx, row.status.vmid).await? {
                    return self.cloned(ctx, r, row, now, true).await;
                }
                Err(Error::Pve(e))
            }
        }
    }

    /// Records the clone as done (the VM must be visible by then).
    async fn cloned(
        &self,
        ctx: &VmCtx,
        r: &mut Resource<VmSpec, VmStatus>,
        row: &mut VmRow,
        now: OffsetDateTime,
        adopted: bool,
    ) -> Result<Outcome> {
        if ctx.pve.find_vm(row.status.vmid).await?.is_none() {
            return Ok(wait("the clone is not visible yet", VISIBLE_POLL));
        }
        ensure_true(
            r,
            ConditionType::Cloned,
            Some(row.status.vmid.to_string()),
            now,
        );
        row::set_power(&ctx.pool, r.id.as_uuid(), VmPowerState::Provisioning).await?;
        row.status.power_state = VmPowerState::Provisioning;
        r.status = row.status.clone();
        Ok(Outcome::Progress(Step {
            seq: 1,
            name: "clone",
            outcome: if adopted {
                StepOutcome::Skipped
            } else {
                StepOutcome::Ok
            },
        }))
    }

    /// The template to clone: the host's cached copy of the build first (fast,
    /// local), then the NAS template. The boot disk always goes on the
    /// selected host's storage.
    async fn template_for(&self, ctx: &VmCtx, row: &VmRow) -> Result<Option<(u32, String)>> {
        let host_storage: Option<String> =
            sqlx::query_scalar("select pve_storage from host_storages where id = $1")
                .bind(row.status.boot_storage_id)
                .fetch_optional(&ctx.pool)
                .await?;
        let cached: Option<i32> = sqlx::query_scalar(
            "select template_vmid from host_image_cache where host_id = $1 and build_id = $2",
        )
        .bind(row.status.host_id)
        .bind(row.spec.image_build_id)
        .fetch_optional(&ctx.pool)
        .await?;
        if let Some(template_vmid) = cached {
            return Ok(host_storage.map(|s| (u32::try_from(template_vmid).unwrap_or(0), s)));
        }
        let nas: Option<i32> =
            sqlx::query_scalar("select template_vmid from image_builds where id = $1")
                .bind(row.spec.image_build_id)
                .fetch_optional(&ctx.pool)
                .await?;
        Ok(nas.and_then(|template_vmid| {
            host_storage.map(|s| (u32::try_from(template_vmid).unwrap_or(0), s))
        }))
    }

    // ---- step 3: configure -------------------------------------------------

    /// The config diff for the cloned VM; an empty diff means the step is
    /// done. `Err(DiskTooSmall)` when the boot disk would have to shrink.
    async fn configure_update_for(
        &self,
        ctx: &VmCtx,
        row: &VmRow,
        vm: &Vm,
    ) -> Result<VmConfigUpdate> {
        let (vnet_id, disk) = self.vnet_and_disk(ctx, row, vm).await?;
        let input = ConfigureInput {
            spec: &row.spec,
            status: &row.status,
            name: &row.name,
            uid: row.id,
            tag: ctx.pve.guard().tag(),
            vnet_id: &vnet_id,
            disk: disk.as_ref(),
            config: &vm.config,
        };
        match configure_diff(&input) {
            Some(diff) => {
                let mut update = VmConfigUpdate::new();
                for (key, value) in diff {
                    update = update.set(&key, value);
                }
                Ok(update)
            }
            None => Err(Error::DiskTooSmall(disk_gib(disk.as_ref()).unwrap_or(0))),
        }
    }

    /// Whether the cloned VM already matches the spec and the disk fits.
    pub(super) async fn configure_is_empty(
        &self,
        ctx: &VmCtx,
        row: &VmRow,
        vm: &Vm,
    ) -> Result<bool> {
        Ok(update_is_empty(
            &self.configure_update_for(ctx, row, vm).await?,
        ))
    }

    pub(super) async fn step_configure(
        &self,
        ctx: &VmCtx,
        r: &mut Resource<VmSpec, VmStatus>,
        row: &mut VmRow,
        vm: &Vm,
    ) -> Result<Outcome> {
        let update = self.configure_update_for(ctx, row, vm).await?;
        if update_is_empty(&update) {
            return Ok(Outcome::Progress(Step {
                seq: 2,
                name: "configure",
                outcome: StepOutcome::Skipped,
            }));
        }
        ctx.pve.set_vm_config(row.status.vmid, &update).await?;
        r.status = row.status.clone();
        Ok(Outcome::Progress(Step {
            seq: 2,
            name: "configure",
            outcome: StepOutcome::Ok,
        }))
    }

    /// The subnet VNet and the boot-disk volume of the cloned VM.
    async fn vnet_and_disk(
        &self,
        ctx: &VmCtx,
        row: &VmRow,
        vm: &Vm,
    ) -> Result<(String, Option<pve_client::StorageVolume>)> {
        let vnet_id: String = sqlx::query_scalar("select vnet_id from subnets where id = $1")
            .bind(row.spec.subnet_id)
            .fetch_one(&ctx.pool)
            .await
            .map_err(|_| Error::SubnetGone {
                subnet: row.spec.subnet_id,
            })?;
        let storage: Option<String> =
            sqlx::query_scalar("select pve_storage from host_storages where id = $1")
                .bind(row.status.boot_storage_id)
                .fetch_optional(&ctx.pool)
                .await?;
        let disk = match storage {
            Some(storage) => {
                let volumes = ctx.pve.storage_content(&vm.node, &storage, None).await?;
                let prefix = format!("{storage}:vm-{}-disk", row.status.vmid);
                volumes.into_iter().find(|v| v.volid.starts_with(&prefix))
            }
            None => None,
        };
        Ok((vnet_id, disk))
    }
}
