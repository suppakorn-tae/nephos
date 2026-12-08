//! Provider trait impl: validate, reconcile and delete a subnet.

use crate::alloc::sync_internet_access;
use crate::*;

#[async_trait]
impl Provider for SubnetProvider {
    const KIND: &'static str = "subnet";

    type Spec = Spec;
    type Status = Status;
    type Ctx = Ctx;

    /// Pure shape checks: nothing is mutated (validate runs in the API).
    async fn validate(
        &self,
        ctx: &Self::Ctx,
        new: &Self::Spec,
        old: Option<&Self::Spec>,
    ) -> std::result::Result<(), ValidationFailure> {
        if let Some(old) = old {
            let immutable = if new.vpc_id != old.vpc_id {
                Some("vpc_id")
            } else if new.cidr != old.cidr {
                Some("cidr")
            } else if new.vni != old.vni {
                Some("vni")
            } else {
                None
            };
            if let Some(field) = immutable {
                return Err(ValidationFailure::new(
                    format!("`{field}` cannot change after the subnet is created"),
                    Some("only `snat` can be changed; create a new subnet instead".into()),
                ));
            }
        }
        if let Some(cidr) = &new.cidr {
            let net: Ipv4Net = cidr.parse().map_err(|_| {
                ValidationFailure::new(format!("`{cidr}` is not a valid CIDR"), None)
            })?;
            if net.prefix_len() != 24 || net.network() != net.addr() {
                return Err(ValidationFailure::new(
                    format!("`{cidr}` is not a /24 network such as 172.16.4.0/24"),
                    Some("pick a whole-octet /24 inside the VPC range".into()),
                ));
            }
            if !nephos_ipam::in_range(&ctx.range, &net) {
                return Err(ValidationFailure::new(
                    format!("`{cidr}` is outside the VPC range {}", ctx.range),
                    Some("pick a /24 from the address map".into()),
                ));
            }
        }
        if let Some(vni) = new.vni
            && !(1..=VNI_MAX).contains(&vni)
        {
            return Err(ValidationFailure::new(
                format!("VNI {vni} is outside 1..={VNI_MAX}"),
                Some("pick a VNI between 1 and 16777215".into()),
            ));
        }
        Ok(())
    }

    /// Move the real world one step toward the spec (ARC-03: safe to repeat).
    async fn reconcile(
        &self,
        ctx: &Self::Ctx,
        r: &mut Resource<Self::Spec, Self::Status>,
    ) -> Outcome {
        let now = OffsetDateTime::now_utc();
        r.phase = Phase::Provisioning;
        r.clear_error();

        // Step 1: allocate the /24, VNI and VNet id.
        if r.status.cidr.is_none() {
            return self.allocate(ctx, r, now).await;
        }

        let (Some(cidr_text), Some(vni), Some(vnet_id)) = (
            r.status.cidr.clone(),
            r.status.vni,
            r.status.vnet_id.clone(),
        ) else {
            return Outcome::Failed(UserError::new("stale subnet allocation".to_owned(), None));
        };
        let Ok(cidr) = cidr_text.parse::<Ipv4Net>() else {
            return Outcome::Failed(UserError::new("stale subnet allocation".to_owned(), None));
        };
        let vnet_id = vnet_id.as_str();

        // Step 1b: an apply is in flight. Nothing new is staged until it ends
        // (so what it covers is exactly what `needs_apply` recorded).
        if let Some(upid) = r.status.apply_task.clone() {
            match ctx.sdn.apply_state(&upid).await {
                Ok(ApplyState::Running) => {
                    return Outcome::Wait(WaitReason::new("sdn apply"), APPLY_POLL);
                }
                Ok(ApplyState::Done) => {
                    r.status.apply_task = None;
                    r.status.needs_apply = false;
                }
                Ok(ApplyState::Failed(exit)) => {
                    // Staged changes stay staged: the next run applies again.
                    r.status.apply_task = None;
                    return Outcome::Failed(UserError::new(
                        format!("failed to apply SDN: {exit}"),
                        Some("check the Proxmox task log".to_owned()),
                    ));
                }
                // could not ask: the task may be fine, ask again soon
                Err(_) => return Outcome::Wait(WaitReason::new("sdn apply"), RETRY_AFTER),
            }
        }

        // Step 2: create the VNet.
        if !r.status.vnet_created {
            let zone = match Self::zone_of(ctx, r.spec.vpc_id).await {
                Ok(z) => z,
                Err(e) => return Outcome::Failed(UserError::new(e.to_string(), None)),
            };
            let created = match ctx
                .sdn
                .ensure_vnet(&zone, vnet_id, vni as u32, &format!("subnet {}", r.name))
                .await
            {
                Ok(c) => c,
                Err(e) if r.status.recreating => {
                    tracing::warn!(error = %e, "recreating the vnet failed, will retry");
                    return Outcome::Wait(WaitReason::new("recreating the SDN vnet"), RETRY_AFTER);
                }
                Err(e) => return Outcome::Failed(UserError::new(e.to_string(), None)),
            };
            r.status.vnet_created = true;
            r.status.needs_apply = true;
            r.set_condition(Condition::new(
                ConditionType::Configured,
                ConditionStatus::True,
                r.generation,
                now,
            ));
            return Outcome::Progress(Step {
                seq: 1,
                name: "vnet",
                outcome: if created {
                    StepOutcome::Ok
                } else {
                    StepOutcome::Skipped
                },
            });
        }

        // Step 3: create the SDN subnet with its gateway. It is created with
        // the spec's SNAT flag, which `status.snat` then records.
        if !r.status.subnet_created {
            let gateway = gateway_of(&cidr);
            let created = match ctx
                .sdn
                .ensure_subnet(vnet_id, &cidr.to_string(), gateway, r.spec.snat)
                .await
            {
                Ok(c) => c,
                // The subnet was there and is gone: guests may still be using
                // this gateway, and a Failed state would let another
                // provider's cluster-wide apply drop it. Look again soon.
                Err(e) if r.status.recreating => {
                    tracing::warn!(error = %e, "recreating the subnet failed, will retry");
                    return Outcome::Wait(
                        WaitReason::new("recreating the SDN subnet"),
                        RETRY_AFTER,
                    );
                }
                Err(e) => return Outcome::Failed(UserError::new(e.to_string(), None)),
            };
            r.status.subnet_created = true;
            r.status.recreating = false;
            // Only record the SNAT flag when we actually created the subnet.
            // When we adopted an existing subnet, `ensure_subnet` did not
            // change its SNAT, so `status.snat` must stay as-is and let step 4
            // enforce the desired flag (otherwise a lost status write would
            // make step 4 think the switch already happened and miss it).
            if created {
                r.status.snat = r.spec.snat;
            }
            r.status.needs_apply = true;
            return Outcome::Progress(Step {
                seq: 2,
                name: "subnet",
                outcome: if created {
                    StepOutcome::Ok
                } else {
                    StepOutcome::Skipped
                },
            });
        }

        // Step 4: the internet switch changed. The SDN subnet is updated in
        // place (never deleted and recreated), so a running guest keeps its
        // gateway and SNAT while the flag flips (R-02).
        if r.status.snat != r.spec.snat {
            match ctx
                .sdn
                .update_subnet(vnet_id, &cidr.to_string(), r.spec.snat)
                .await
            {
                Ok(SubnetUpdate::Changed) => {
                    r.status.snat = r.spec.snat;
                    r.status.needs_apply = true;
                    return Outcome::Progress(Step {
                        seq: 3,
                        name: "snat",
                        outcome: StepOutcome::Ok,
                    });
                }
                // already right (a lost status write): nothing to stage
                Ok(SubnetUpdate::Unchanged) => r.status.snat = r.spec.snat,
                // gone from Proxmox: step 3 creates it again with the new flag
                Ok(SubnetUpdate::Missing) => {
                    // the VNet may be gone too; ensuring it is a no-op if not
                    r.status.vnet_created = false;
                    r.status.subnet_created = false;
                    r.status.recreating = true;
                    return Outcome::Progress(Step {
                        seq: 3,
                        name: "snat",
                        outcome: StepOutcome::Skipped,
                    });
                }
                Err(e) => return Outcome::Failed(UserError::new(e.to_string(), None)),
            }
        }

        // `subnets.internet_access` follows `status.snat` (NET-07).
        if let Err(e) = sync_internet_access(ctx, r.id, r.status.snat).await {
            tracing::warn!(error = %e, "writing internet_access failed, will retry");
            return Outcome::Wait(WaitReason::new("saving internet access"), RETRY_AFTER);
        }

        // Step 5: apply what was staged (only when something was) and keep
        // the task ID. Ready is marked once the task has finished (step 1b).
        if r.status.needs_apply {
            match ctx.sdn.apply().await {
                Ok(upid) => {
                    r.status.apply_task = Some(upid);
                    return Outcome::Wait(WaitReason::new("sdn apply"), APPLY_POLL);
                }
                // the cluster-wide apply can collide with another provider's
                Err(e) => {
                    tracing::warn!(error = %e, "sdn apply failed, will retry");
                    return Outcome::Wait(WaitReason::new("sdn apply"), RETRY_AFTER);
                }
            }
        }

        r.mark_observed();
        r.phase = Phase::Ready;
        r.set_condition(Condition::new(
            ConditionType::Ready,
            ConditionStatus::True,
            r.generation,
            now,
        ));
        Outcome::Done
    }

    /// Remove what this subnet created in the real world (ARC-08). Children
    /// are already gone; the engine frees the IPAM allocation and the row.
    ///
    /// The VNet and subnet are looked up in Proxmox rather than trusted from
    /// the status flags (a status write can be lost after a create), and the
    /// removal is applied. Every call is idempotent.
    ///
    /// If the persisted status lost `vnet_id`/`cidr` (a crash between the
    /// create and the status write), the targets are re-read from the `subnets`
    /// row — the source of truth — so deletion never orphans a VNet.
    async fn delete(&self, ctx: &Self::Ctx, r: &mut Resource<Self::Spec, Self::Status>) -> Outcome {
        let (vnet_id, cidr) = match self.delete_targets(ctx, r).await {
            Ok(Some(t)) => t,
            Ok(None) => return Outcome::Done, // nothing was ever allocated
            Err(e) => {
                tracing::warn!(error = %e, "reading the subnet row failed, will retry");
                return Outcome::Wait(WaitReason::new("reading the subnet"), RETRY_AFTER);
            }
        };
        let vnet_id = vnet_id.as_str();
        let cidr = cidr.as_str();

        // An apply issued for the removal: wait for it. This comes first, so
        // nothing is staged while it runs.
        if let Some(upid) = r.status.apply_task.clone() {
            match ctx.sdn.apply_state(&upid).await {
                Ok(ApplyState::Running) | Err(_) => {
                    return Outcome::Wait(WaitReason::new("sdn apply"), APPLY_POLL);
                }
                Ok(ApplyState::Done) => {
                    // Only an apply issued after the removal covers it; one
                    // left over from reconcile may predate the delete.
                    if r.status.removal_task {
                        r.status.removal_applied = true;
                    }
                    r.status.apply_task = None;
                    r.status.removal_task = false;
                    r.status.needs_apply = false;
                }
                Ok(ApplyState::Failed(exit)) => {
                    r.status.apply_task = None;
                    r.status.removal_task = false;
                    return Outcome::Failed(UserError::new(
                        format!("failed to apply SDN: {exit}"),
                        Some("check the Proxmox task log".to_owned()),
                    ));
                }
            }
        }

        match ctx.sdn.delete_subnet(vnet_id, cidr).await {
            Ok(false) => {} // already gone
            Ok(true) => {
                r.status.removal_applied = false;
                return Outcome::Progress(Step {
                    seq: 0,
                    name: "delete-subnet",
                    outcome: StepOutcome::Ok,
                });
            }
            Err(e) => return Outcome::Failed(UserError::new(e.to_string(), None)),
        }

        match ctx.sdn.delete_vnet(vnet_id).await {
            Ok(false) => {}
            Ok(true) => {
                r.status.removal_applied = false;
                return Outcome::Progress(Step {
                    seq: 1,
                    name: "delete-vnet",
                    outcome: StepOutcome::Ok,
                });
            }
            Err(e) => return Outcome::Failed(UserError::new(e.to_string(), None)),
        }

        // Both objects are gone from Proxmox's configuration, but whether the
        // removal went live is not read from there: a lost status write could
        // hide a staged delete. So apply once for every delete run that has
        // not recorded a finished apply (applying nothing is harmless).
        if !r.status.removal_applied {
            return match ctx.sdn.apply().await {
                Ok(upid) => {
                    r.status.apply_task = Some(upid);
                    r.status.removal_task = true;
                    Outcome::Wait(WaitReason::new("sdn apply"), APPLY_POLL)
                }
                // the cluster-wide apply can collide with another provider's
                Err(e) => {
                    tracing::warn!(error = %e, "sdn apply failed, will retry");
                    Outcome::Wait(WaitReason::new("sdn apply"), RETRY_AFTER)
                }
            };
        }

        r.phase = Phase::Deleting;
        Outcome::Done
    }
}
