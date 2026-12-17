//! Provider trait impl: validate, reconcile and delete a subnet.

#[path = "gateway_wake.rs"]
mod gateway_wake;

use crate::alloc::sync_internet_access;
use crate::*;
use gateway_wake::wake_gateway;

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
            if let Some(outcome) = Self::check_parent(ctx, r.spec.vpc_id).await {
                return outcome;
            }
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

        // Step 1b: an apply is in flight (its ticket was taken in step 5).
        // Nothing new is staged until the batched applier reaches the ticket.
        if let Some(ticket) = r.status.apply_ticket {
            match nephos_store::sdn_apply::progress(&ctx.pool).await {
                Ok((applied, err)) => {
                    if applied >= ticket {
                        // The applier reached our ticket: everything staged is
                        // live. Clear the ticket and keep going.
                        r.status.apply_ticket = None;
                        r.status.needs_apply = false;
                    } else {
                        // Not applied yet; a failed apply is retried by the
                        // applier, so we just wait (never an operation failure).
                        let reason = err
                            .map(|e| format!("sdn apply failed, retrying: {e}"))
                            .unwrap_or_else(|| "sdn apply".to_owned());
                        return Outcome::Wait(WaitReason::new(reason), APPLY_POLL);
                    }
                }
                // could not read progress: the applier will catch up, ask again
                Err(_) => return Outcome::Wait(WaitReason::new("sdn apply"), APPLY_POLL),
            }
        }

        // Step 2: create the VNet.
        if !r.status.vnet_created {
            let zone = match Self::zone_of(ctx, r.spec.vpc_id).await {
                Ok(z) => z,
                Err(outcome) => return outcome,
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

        // Step 5: take an SDN apply ticket for what was staged, then wait for
        // the batched applier to reach it (step 1b). Ready is marked once the
        // ticket is applied.
        if r.status.needs_apply {
            match nephos_store::sdn_apply::request(&ctx.pool).await {
                Ok(ticket) => {
                    r.status.apply_ticket = Some(ticket);
                    return Outcome::Wait(WaitReason::new("sdn apply"), APPLY_POLL);
                }
                // the cluster-wide apply can collide with another provider's
                Err(e) => {
                    tracing::warn!(error = %e, "failed to request an SDN apply ticket, will retry");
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
        wake_gateway(&ctx.pool, r.spec.vpc_id).await;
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
            Ok(None) => {
                wake_gateway(&ctx.pool, r.spec.vpc_id).await;
                return Outcome::Done; // nothing was ever allocated
            }
            Err(e) => {
                tracing::warn!(error = %e, "reading the subnet row failed, will retry");
                return Outcome::Wait(WaitReason::new("reading the subnet"), RETRY_AFTER);
            }
        };

        // Project teardown can delete VMs and the subnet in separate jobs.
        match sqlx::query_as::<_, (i64, i64)>(
            "select count(*) filter (where r.deleting_at is not null),
                    count(*) filter (where r.deleting_at is null)
             from virtual_machines v join resources r on r.id = v.id
             where v.subnet_id = $1",
        )
        .bind(r.id.as_uuid())
        .fetch_one(&ctx.pool)
        .await
        {
            Ok((deleting, _)) if deleting > 0 => {
                return Outcome::Wait(
                    WaitReason::new("waiting for the subnet's VMs to be deleted"),
                    Duration::from_secs(10),
                );
            }
            Ok((_, live)) if live > 0 => {
                return Outcome::Failed(UserError::new(
                    "the subnet still has virtual machines",
                    Some("delete or move its VMs first".into()),
                ));
            }
            Ok(_) => {}
            Err(e) => {
                tracing::warn!(error = %e, "checking for VMs using the subnet failed, will retry");
                return Outcome::Wait(WaitReason::new("reading the subnet"), RETRY_AFTER);
            }
        }

        let vnet_id = vnet_id.as_str();
        let cidr = cidr.as_str();

        // An apply covering the removal is in flight: wait for it. A ticket
        // taken after the removal is staged always covers it, so there is no
        // separate "removal apply" flag.
        if let Some(ticket) = r.status.apply_ticket {
            match nephos_store::sdn_apply::progress(&ctx.pool).await {
                Ok((applied, err)) => {
                    if applied >= ticket {
                        // The removal is live. Clear the ticket and finish.
                        r.status.apply_ticket = None;
                        r.status.removal_applied = true;
                    } else {
                        let reason = err
                            .map(|e| format!("sdn apply failed, retrying: {e}"))
                            .unwrap_or_else(|| "sdn apply".to_owned());
                        return Outcome::Wait(WaitReason::new(reason), APPLY_POLL);
                    }
                }
                Err(_) => return Outcome::Wait(WaitReason::new("sdn apply"), APPLY_POLL),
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

        // Both objects are gone from Proxmox's configuration. Apply once for
        // every delete run that has not recorded a finished apply (applying
        // nothing is harmless).
        if !r.status.removal_applied {
            match nephos_store::sdn_apply::request(&ctx.pool).await {
                Ok(ticket) => {
                    r.status.apply_ticket = Some(ticket);
                    return Outcome::Wait(WaitReason::new("sdn apply"), APPLY_POLL);
                }
                Err(e) => {
                    tracing::warn!(error = %e, "failed to request an SDN apply ticket, will retry");
                    return Outcome::Wait(WaitReason::new("sdn apply"), RETRY_AFTER);
                }
            }
        }

        r.phase = Phase::Deleting;
        wake_gateway(&ctx.pool, r.spec.vpc_id).await;
        Outcome::Done
    }
}
