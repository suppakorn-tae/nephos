//! Create path: place, clone, configure.

use super::*;

impl VmSpec {
    pub(crate) fn placement_request(&self) -> Result<nephos_sched::Request> {
        Ok(nephos_sched::Request {
            vcpu: self.vcpu,
            memory_mib: i64::try_from(self.memory_mib).map_err(|_| Error::BadRowValue {
                column: "memory_mib",
                value: "out of range".into(),
            })?,
            disk_bytes: i64::try_from(self.boot_disk_gib)
                .ok()
                .and_then(|gib| gib.checked_mul(GIB))
                .ok_or_else(|| Error::BadRowValue {
                    column: "boot_disk_gib",
                    value: "out of range".into(),
                })?,
            storage_class: self.boot_storage_class_id,
            pinned_host: self.pinned_host_id,
        })
    }
}

impl VmProvider {
    // ---- step 1: place -----------------------------------------------------

    /// Chooses the host and storage (nephos-sched), reserves the address
    /// and marks the placement with the derived MAC.
    pub(super) async fn step_place(
        &self,
        ctx: &VmCtx,
        r: &mut Resource<VmSpec, VmStatus>,
        row: &mut VmRow,
        now: OffsetDateTime,
    ) -> Result<Outcome> {
        let overhead_mib = nephos_store::vm_memory_overhead_mib(&ctx.pool).await?;
        let cluster_limits = nephos_store::cluster_limits(&ctx.pool).await?;
        let id = r.id.as_uuid();
        let mac = crate::mac::MacAddress::from_uuid(id);
        let mut can_retry = true;
        loop {
            let mut request = row.spec.placement_request()?;
            if let Some(snapshot) = row.restore_snapshot_id {
                request.pinned_host = Some(restore::source_host(&ctx.pool, row, snapshot).await?);
            }
            let candidates = nephos_store::hosts::candidates(&ctx.pool, overhead_mib).await?;
            let placement = nephos_sched::place(
                &candidates,
                &request,
                nephos_sched::Thresholds::default(),
                cluster_limits,
            )?;
            match row::set_placement(&ctx.pool, row, &placement, overhead_mib, &mac).await? {
                row::Placed::Recorded | row::Placed::AlreadyPlaced => break,
                row::Placed::HostNoLongerFits(_) if can_retry => can_retry = false,
                row::Placed::HostNoLongerFits(reason) => return Err(reason.into()),
            }
        }
        r.spec = row.spec.clone();
        if row.status.private_ip.is_none() {
            let ip =
                crate::gateway_bump::allocate_and_bump(&ctx.pool, id, row.spec.subnet_id).await?;
            row.status.private_ip = Some(ip.to_string());
        }
        r.status = row.status.clone();
        ensure_true(
            r,
            ConditionType::Placed,
            row.status.host_id.map(|h| format!("host={h}")),
            now,
        );
        debug!(
            host = ?row.status.host_id,
            storage = ?row.status.boot_storage_id,
            ip = ?row.status.private_ip,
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
    pub(super) async fn cloned(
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
        let Some(build) = row.spec.image_build_id else {
            return Ok(None);
        };
        let host_storage: Option<String> =
            sqlx::query_scalar("select pve_storage from host_storages where id = $1")
                .bind(row.status.boot_storage_id)
                .fetch_optional(&ctx.pool)
                .await?;
        let cached: Option<i32> = sqlx::query_scalar(
            "select template_vmid from host_image_cache where host_id = $1 and build_id = $2",
        )
        .bind(row.status.host_id)
        .bind(build)
        .fetch_optional(&ctx.pool)
        .await?;
        if let Some(template_vmid) = cached {
            return Ok(host_storage.map(|s| (u32::try_from(template_vmid).unwrap_or(0), s)));
        }
        let nas: Option<i32> =
            sqlx::query_scalar("select template_vmid from image_builds where id = $1")
                .bind(build)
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
        let diff = if row.restore_snapshot_id.is_some() {
            crate::configure::restore_diff(&input)
        } else {
            configure_diff(&input)
        };
        match diff {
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
