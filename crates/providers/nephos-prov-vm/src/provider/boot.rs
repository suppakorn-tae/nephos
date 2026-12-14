//! Boot path: cloud-init, start, ready, rollback.

use super::*;
use crate::cloudinit::{
    TAILSCALE_STORAGE, TAILSCALE_VOLUME, addon_vendor_data_for_vm, addon_vendor_volume,
    cloud_init_with_vendor,
};

impl VmProvider {
    // ---- step 4: cloud-init ------------------------------------------------

    pub(crate) async fn step_cloud_init(
        &self,
        ctx: &VmCtx,
        r: &mut Resource<VmSpec, VmStatus>,
        row: &mut VmRow,
        vm: &Vm,
        now: OffsetDateTime,
    ) -> Result<Outcome> {
        let input = self.cloud_init_input(ctx, r, row).await?;
        let addon_vendor = if row.restore_snapshot_id.is_none() {
            addon_vendor_data_for_vm(&ctx.pool, row.id, &input)
                .await?
                .map(|data| addon_vendor_volume(row.id, &data))
        } else {
            None
        };
        let update = if row.restore_snapshot_id.is_some() {
            crate::cloudinit::restore_cloud_init_update(&input, vm)
        } else if let Some(volume) = &addon_vendor {
            let expected = format!("vendor={volume}");
            if vm
                .config_str("cicustom")
                .is_some_and(|value| value != expected)
            {
                return Err(Error::AddonCloudInitConflict);
            }
            // The host-side writer stages this content-addressed volume before boot.
            let volumes = ctx
                .pve
                .storage_content(&vm.node, TAILSCALE_STORAGE, None)
                .await?;
            if !volumes.iter().any(|item| &item.volid == volume) {
                return Ok(wait(
                    "waiting for the add-on cloud-init snippet",
                    VISIBLE_POLL,
                ));
            }
            cloud_init_with_vendor(&input, vm, volume)
        } else {
            (!cloud_init_applied(&input, vm)).then(|| cloud_init_update(&input))
        };
        let Some(update) = update else {
            ensure_true(
                r,
                ConditionType::Configured,
                Some("cloud-init applied".to_owned()),
                now,
            );
            return Ok(Outcome::Progress(Step {
                seq: 3,
                name: "cloud-init",
                outcome: StepOutcome::Skipped,
            }));
        };
        if input.install_tailscale && addon_vendor.is_none() {
            let expected = format!("vendor={TAILSCALE_VOLUME}");
            if vm
                .config_str("cicustom")
                .is_some_and(|value| value != expected)
            {
                return Err(Error::TailscaleCloudInit(
                    "the image already has custom cloud-init data",
                ));
            }
            let volumes = ctx
                .pve
                .storage_content(&vm.node, TAILSCALE_STORAGE, None)
                .await
                .map_err(|_| {
                    Error::TailscaleCloudInit(
                        "cannot read the nephos-snippets storage on the VM host",
                    )
                })?;
            if !volumes
                .iter()
                .any(|volume| volume.volid == TAILSCALE_VOLUME)
            {
                return Err(Error::TailscaleCloudInit(
                    "tailscale-vendor.yaml is missing from nephos-snippets",
                ));
            }
        }
        ctx.pve.set_vm_config(row.status.vmid, &update).await?;
        ensure_true(
            r,
            ConditionType::Configured,
            Some("cloud-init applied".to_owned()),
            now,
        );
        Ok(Outcome::Progress(Step {
            seq: 3,
            name: "cloud-init",
            outcome: StepOutcome::Ok,
        }))
    }

    /// The cloud-init input: the spec, the keys from `vm_ssh_keys`, the
    /// gateway address (AD-06) and the VPC search domain (ARC-09).
    async fn cloud_init_input(
        &self,
        ctx: &VmCtx,
        r: &Resource<VmSpec, VmStatus>,
        row: &VmRow,
    ) -> Result<CloudInitInput> {
        let (vpc_id, cidr_text): (Uuid, String) =
            sqlx::query_as("select vpc_id, cidr::text from subnets where id = $1")
                .bind(row.spec.subnet_id)
                .fetch_one(&ctx.pool)
                .await
                .map_err(|_| Error::SubnetGone {
                    subnet: row.spec.subnet_id,
                })?;
        let cidr: Ipv4Net = cidr_text.parse().map_err(|_| Error::BadRowValue {
            column: "cidr",
            value: cidr_text,
        })?;
        let vpc_name: Option<String> =
            sqlx::query_scalar("select name from resources where id = $1 and kind = 'vpc'")
                .bind(vpc_id)
                .fetch_optional(&ctx.pool)
                .await?;
        let ssh_keys: Vec<String> = sqlx::query_scalar(
            "select public_key from vm_ssh_keys where vm_id = $1 order by added_at, fingerprint",
        )
        .bind(r.id.as_uuid())
        .fetch_all(&ctx.pool)
        .await?;
        let password_hash: Option<String> = sqlx::query_scalar(
            "select case when password_login then password_hash end \
                 from virtual_machines where id = $1",
        )
        .bind(r.id.as_uuid())
        .fetch_one(&ctx.pool)
        .await?;
        let install_tailscale = sqlx::query_scalar(
            "select exists (select 1 from tailscale_nodes t join resources r on r.id = t.id
             where t.vm_id = $1 and t.node_type = 'machine' and r.deleting_at is null)",
        )
        .bind(r.id.as_uuid())
        .fetch_one(&ctx.pool)
        .await?;
        Ok(CloudInitInput {
            login_user: row.spec.login_user.clone(),
            ssh_keys,
            password_hash: password_hash.map(PasswordHash),
            hostname: r.name.clone(),
            // The VPC gateway at `.2` runs dnsmasq (NET-11, #246).
            nameserver: Some(nephos_ipam::gateway_leg_address(cidr)),
            search_domain: vpc_name.map(|n| format!("{n}.internal")),
            package_upgrade: row.spec.package_upgrade,
            serial_console: row.spec.serial_console,
            install_tailscale,
        })
    }

    // ---- step 5: start -----------------------------------------------------

    pub(super) async fn step_start(
        &self,
        ctx: &VmCtx,
        r: &mut Resource<VmSpec, VmStatus>,
        row: &mut VmRow,
        now: OffsetDateTime,
    ) -> Result<Outcome> {
        // Checkpointed start task (a crash between the call and the record).
        if let Some(upid) = &row.status.pve_task_upid {
            match ctx.pve.wait_task(&Upid::parse(upid)?, TASK_WAIT).await {
                Ok(()) => {}
                Err(pve_client::Error::TaskTimeout { .. }) => {
                    return Ok(wait("the start task is still running", TASK_WAIT_AFTER));
                }
                Err(e) => return Err(Error::Pve(e)),
            }
            row::set_task_upid(&ctx.pool, r.id.as_uuid(), None).await?;
            row.status.pve_task_upid = None;
        }
        // Already running: nothing to do (a concurrent start won the race, or
        // a retry after a crash in the ready step).
        let status = ctx.pve.vm_status(row.status.vmid).await?;
        if status.power() == PowerState::Running {
            ensure_true(
                r,
                ConditionType::Booted,
                Some(format!("started={}", rfc3339(now))),
                now,
            );
            return Ok(Outcome::Progress(Step {
                seq: 4,
                name: "start",
                outcome: StepOutcome::Skipped,
            }));
        }
        let Some(upid) = ctx.pve.start_vm(row.status.vmid).await? else {
            // Power said not-running, start saw it running: the read was
            // stale. Loop once with a fresh read instead of recursing.
            let status = ctx.pve.vm_status(row.status.vmid).await?;
            if status.power() == PowerState::Running {
                ensure_true(
                    r,
                    ConditionType::Booted,
                    Some(format!("started={}", rfc3339(now))),
                    now,
                );
                return Ok(Outcome::Progress(Step {
                    seq: 4,
                    name: "start",
                    outcome: StepOutcome::Skipped,
                }));
            }
            return Err(Error::VmGone {
                vmid: row.status.vmid,
            });
        };
        let upid = upid.to_string();
        row::set_task_upid(&ctx.pool, r.id.as_uuid(), Some(&upid)).await?;
        row.status.pve_task_upid = Some(upid.clone());
        row::set_power(&ctx.pool, r.id.as_uuid(), VmPowerState::Booting).await?;
        row.status.power_state = VmPowerState::Booting;
        // Record the start before waiting: the ready deadline (VM-04) is
        // measured from this instant even across a crash.
        ensure_true(
            r,
            ConditionType::Booted,
            Some(format!("started={}", rfc3339(now))),
            now,
        );
        match ctx.pve.wait_task(&Upid::parse(&upid)?, TASK_WAIT).await {
            Ok(()) => {
                row::set_task_upid(&ctx.pool, r.id.as_uuid(), None).await?;
                row.status.pve_task_upid = None;
                r.status = row.status.clone();
                Ok(Outcome::Progress(Step {
                    seq: 4,
                    name: "start",
                    outcome: StepOutcome::Ok,
                }))
            }
            Err(pve_client::Error::TaskTimeout { .. }) => {
                Ok(wait("the start task is still running", TASK_WAIT_AFTER))
            }
            Err(e) => Err(Error::Pve(e)),
        }
    }

    // ---- step 6: ready -----------------------------------------------------

    pub(super) async fn step_ready(
        &self,
        ctx: &VmCtx,
        r: &mut Resource<VmSpec, VmStatus>,
        row: &mut VmRow,
        now: OffsetDateTime,
    ) -> Result<Outcome> {
        // Sync the power state from Proxmox on the way through.
        let status = ctx.pve.vm_status(row.status.vmid).await?;
        match status.power() {
            PowerState::Running => sync_power(r, row, PowerState::Running),
            // A started VM that is stopped again is broken (VM-06).
            PowerState::Stopped => return Err(Error::StoppedDuringBoot),
            PowerState::Other => {
                return Ok(wait(format!("the VM is {}", status.status), GUEST_POLL));
            }
        }
        // The column is `inet`, read as text (`172.16.5.2/32`); the guest
        // agent reports the bare address.
        let ip = row
            .status
            .private_ip
            .as_deref()
            .and_then(|ip| ip.split('/').next())
            .map(str::to_owned)
            .ok_or(Error::IpMissing {
                vmid: row.status.vmid,
            })?;

        // Full images carry a guest agent (IMG-09): ready means the agent
        // answers and reports the reserved address. Basic images have none;
        // for them, running is ready.
        let detail = if self.build_is_basic(ctx, row).await? {
            "the power state is running".to_owned()
        } else {
            let ping = ctx.pve.agent_ping(row.status.vmid).await;
            if ping.is_err() {
                if agent_deadline_passed(r, now, ctx.ready_timeout) {
                    return Err(Error::GuestTimeout);
                }
                return Ok(wait("waiting for the guest agent", GUEST_POLL));
            }
            let interfaces = ctx.pve.agent_interfaces(row.status.vmid).await?;
            let reported = interfaces.iter().any(|iface| {
                iface
                    .ip_addresses
                    .iter()
                    .any(|a| a.address == ip && a.kind == "ipv4")
            });
            if !reported {
                if agent_deadline_passed(r, now, ctx.ready_timeout) {
                    return Err(Error::GuestTimeout);
                }
                return Ok(wait(
                    "the guest has not reported its address yet",
                    GUEST_POLL,
                ));
            }
            format!("the guest agent reports {ip}")
        };

        row::set_power(&ctx.pool, r.id.as_uuid(), VmPowerState::Running).await?;
        row.status.power_state = VmPowerState::Running;
        r.status = row.status.clone();
        r.phase = Phase::Ready;
        ensure_true(r, ConditionType::Ready, Some(detail), now);
        r.mark_observed();
        Ok(Outcome::Done)
    }

    /// Whether the build is a *Basic* image without a guest agent (IMG-09).
    async fn build_is_basic(&self, ctx: &VmCtx, row: &VmRow) -> Result<bool> {
        let Some(build) = row.spec.image_build_id else {
            return Ok(false);
        };
        let kind: String =
            sqlx::query_scalar("select test_result::text from image_builds where id = $1")
                .bind(build)
                .fetch_one(&ctx.pool)
                .await
                .map_err(|_| Error::BuildGone { build })?;
        Ok(kind == "basic")
    }

    // ---- failure cleanup (VM-06) --------------------------------------------

    /// After a failed step: clear the task checkpoint, release the address,
    /// and delete the VM when the clone never completed (a half-clone is
    /// never useful). A completed clone is kept so the user can open the
    /// console and see what failed.
    pub(crate) async fn rollback(&self, ctx: &VmCtx, r: &Resource<VmSpec, VmStatus>) -> Result<()> {
        // Create-time cleanup only: once the VM is Ready it is live and its
        // address is in use. A failed power operation then only drops the
        // task checkpoint so a dead task is not waited on forever.
        if condition_true(r, &ConditionType::Ready) {
            return row::set_task_upid(&ctx.pool, r.id.as_uuid(), None).await;
        }
        if row::load(&ctx.pool, r.id.as_uuid())
            .await?
            .is_some_and(|row| row.restore_snapshot_id.is_some())
        {
            self.delete_inner(ctx, r.id.as_uuid())
                .await
                .map_err(|error| Error::SnapshotRestoreCleanup(Box::new(error)))?;
            crate::gateway_bump::bump_gateway(&ctx.pool, r.spec.subnet_id).await;
            return Ok(());
        }
        let vmid = r.status.vmid;
        let cloned = condition_true(r, &ConditionType::Cloned);
        if !cloned && let Ok(Some(upid)) = ctx.pve.delete_vm(vmid).await {
            let _ = ctx.pve.wait_task(&upid, TASK_WAIT).await;
        }
        row::set_task_upid(&ctx.pool, r.id.as_uuid(), None).await?;
        // Freeing the address changes the gateway host's dnsmasq
        // reservation, so bump its config version (AD-06).
        let released = nephos_ipam::release_vm_address(&ctx.pool, r.id.as_uuid())
            .await
            .unwrap_or(false);
        if released {
            crate::gateway_bump::bump_gateway(&ctx.pool, r.spec.subnet_id).await;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The nameserver a VM gets is the VPC gateway at `.2` (NET-11, #246),
    /// not the SDN anycast router at `.1`, which serves no DNS.
    #[test]
    fn nameserver_is_the_gateway_at_dot_two() {
        let cidr: Ipv4Net = "172.16.5.0/24".parse().unwrap();
        assert_eq!(
            Some(nephos_ipam::gateway_leg_address(cidr)),
            Some(std::net::Ipv4Addr::new(172, 16, 5, 2))
        );
    }
}
