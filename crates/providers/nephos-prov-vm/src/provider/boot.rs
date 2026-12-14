//! Boot path: cloud-init, start, ready, rollback.

use super::*;
use crate::cloudinit::clear_addon_snippet;

mod cloud_init;

impl VmProvider {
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
        clear_addon_snippet(&ctx.pool, r.id.as_uuid()).await?;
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
