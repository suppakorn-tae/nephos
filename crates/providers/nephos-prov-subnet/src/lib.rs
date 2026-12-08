//! Provider for kind subnet: VXLAN VNet + SDN subnet.
//!
//! A subnet is one /24 taken from its VPC's range, paired with a Proxmox VNet
//! (its own VNI) and an SDN subnet whose gateway sits on `.1`. The `snat`
//! flag switches internet access on or off per subnet (NET-02, NET-06,
//! NET-07, NET-09, NET-10, UC-15).
//!
//! Every step is idempotent (ARC-03): an allocation already held is reused, an
//! object already staged in Proxmox is left alone, and deleting removes only
//! what this subnet created. The real world is touched exclusively through
//! [`PveClient`](pve_client::PveClient) (ARC-01); the SDN calls are behind the
//! [`Sdn`](sdn::Sdn) trait so the provider can be unit-tested without a
//! Proxmox cluster.

mod sdn;

use std::net::Ipv4Addr;
use std::time::Duration;

use async_trait::async_trait;
use ipnet::Ipv4Net;
use nephos_core::condition::{Condition, ConditionStatus, ConditionType};
use nephos_core::ids::ResourceId;
use nephos_core::operation::StepOutcome;
use nephos_core::provider::{Outcome, Provider, Step, UserError, ValidationFailure, WaitReason};
use nephos_core::resource::{Phase, Resource};
use nephos_core::utoipa::ToSchema;
use pve_client::PveClient;
use pve_client::SubnetUpdate;
use sdn::{ApplyState, Sdn};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use time::OffsetDateTime;

#[cfg(any(test, feature = "test-util"))]
pub use sdn::FakeSdn;
pub use sdn::PveSdn;

/// The default VPC range subnets are allocated from (NET-02).
pub const DEFAULT_VPC_RANGE: &str = "172.16.0.0/16";
/// First octets of the third byte reserved and never allocated (NET-09).
const RESERVED_OCTETS: u8 = 4;
/// How long to wait before looking again at a slow or failed SDN call.
const RETRY_AFTER: Duration = Duration::from_secs(5);
/// How long to wait before polling an SDN apply task again.
const APPLY_POLL: Duration = Duration::from_secs(3);
/// Largest VXLAN network identifier (24 bits).
const VNI_MAX: i32 = 16_777_215;

/// What the user asks for when creating or updating a subnet.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct Spec {
    /// The VPC this subnet belongs to (its parent resource).
    pub vpc_id: ResourceId,
    /// Chosen /24 inside the VPC range (e.g. `172.16.4.0/24`). `None` means
    /// "suggest the next free /24".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cidr: Option<String>,
    /// Let Proxmox SNAT this subnet's traffic on the exit nodes: internet on.
    /// Off makes the subnet private (NET-07).
    #[serde(default)]
    pub snat: bool,
    /// Chosen VNI (1..=16777215). `None` means derived from the allocated
    /// /24's third octet (NET-06).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vni: Option<i32>,
}

/// What is true about a subnet after it has been applied.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct Status {
    /// Allocated /24; `None` until the allocate step ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cidr: Option<String>,
    /// Assigned VNI.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vni: Option<i32>,
    /// Proxmox VNet ID (`nx……`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vnet_id: Option<String>,
    /// The VNet is staged in Proxmox.
    #[serde(default)]
    pub vnet_created: bool,
    /// The SDN subnet is staged in Proxmox.
    #[serde(default)]
    pub subnet_created: bool,
    /// Effective SNAT / internet access.
    #[serde(default)]
    pub snat: bool,
    /// Something is staged in Proxmox that has not been applied yet.
    #[serde(default)]
    pub needs_apply: bool,
    /// The SDN apply task (UPID) issued for what is staged. Ready is marked
    /// only after it finished.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub apply_task: Option<String>,
    /// The SDN subnet vanished while its SNAT flag was being changed and is
    /// being created again (a failure then waits instead of failing, so a
    /// running guest keeps its gateway).
    #[serde(default)]
    pub recreating: bool,
    /// The removal staged by `delete` was applied.
    #[serde(default)]
    pub removal_applied: bool,
    /// `apply_task` was issued by `delete` for the removal (not a task left
    /// over from `reconcile`, which does not cover it).
    #[serde(default)]
    pub removal_task: bool,
}

/// Services the provider needs while working. `pool` feeds [`nephos_ipam`]
/// allocation; `sdn` stages VNets and subnets in Proxmox (ARC-01); `range`
/// is the VPC /16 to allocate from.
pub struct Ctx {
    pub pool: PgPool,
    pub sdn: Box<dyn Sdn>,
    pub range: Ipv4Net,
}

impl Ctx {
    /// A context backed by the real Proxmox client.
    pub fn new(pool: PgPool, pve: PveClient, range: Ipv4Net) -> Self {
        Self {
            pool,
            sdn: Box::new(PveSdn { pve }),
            range,
        }
    }
}

/// One provider for kind `subnet`.
#[derive(Debug)]
pub struct SubnetProvider;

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

impl SubnetProvider {
    /// The `(vnet_id, cidr)` to delete, resolved from persisted status and, when
    /// a status write was lost, from the `subnets` row (the source of truth).
    async fn delete_targets(
        &self,
        ctx: &Ctx,
        r: &Resource<Spec, Status>,
    ) -> std::result::Result<Option<(String, String)>, sqlx::Error> {
        if let (Some(vnet_id), Some(cidr)) = (r.status.vnet_id.clone(), r.status.cidr.clone()) {
            return Ok(Some((vnet_id, cidr)));
        }
        sqlx::query_as("select vnet_id, cidr::text from subnets where id = $1")
            .bind(r.id.as_uuid())
            .fetch_optional(&ctx.pool)
            .await
    }

    /// The SDN zone of the parent VPC (its `sdn_zone` column).
    async fn zone_of(ctx: &Ctx, vpc_id: ResourceId) -> std::result::Result<String, String> {
        let zone: Option<String> = sqlx::query_scalar("select sdn_zone from vpcs where id = $1")
            .bind(vpc_id.as_uuid())
            .fetch_optional(&ctx.pool)
            .await
            .map_err(|e| format!("reading vpc {vpc_id}: {e}"))?;
        zone.ok_or_else(|| format!("vpc {vpc_id} has no SDN zone"))
    }

    /// Allocate the /24 (chosen or next free), VNI and VNet id, then record
    /// them in the status.
    ///
    /// A retry after a lost status write adopts the row IPAM already holds
    /// for this subnet: what is stored is always what the database says.
    async fn allocate(
        &self,
        ctx: &Ctx,
        r: &mut Resource<Spec, Status>,
        now: OffsetDateTime,
    ) -> Outcome {
        let fail = |msg: String, hint: Option<&str>| {
            Outcome::Failed(UserError::new(msg, hint.map(ToOwned::to_owned)))
        };
        let db_err = |e: sqlx::Error| fail(format!("allocation failed: {e}"), None);

        let held: Option<(String, i32, String)> =
            match sqlx::query_as("select cidr::text, vni, vnet_id from subnets where id = $1")
                .bind(r.id.as_uuid())
                .fetch_optional(&ctx.pool)
                .await
            {
                Ok(h) => h,
                Err(e) => return db_err(e),
            };

        let (cidr, vni, vnet_id) = match held {
            Some((cidr, vni, vnet_id)) => (cidr, vni, vnet_id),
            None => match self.allocate_new(ctx, r).await {
                Ok(t) => t,
                Err(outcome) => return outcome,
            },
        };

        r.status.cidr = Some(cidr);
        r.status.vni = Some(vni);
        r.status.vnet_id = Some(vnet_id);
        r.set_condition(Condition::new(
            ConditionType::Placed,
            ConditionStatus::True,
            r.generation,
            now,
        ));
        Outcome::Progress(Step {
            seq: 0,
            name: "allocate",
            outcome: StepOutcome::Ok,
        })
    }

    /// Insert a new IPAM row. Returns the stored `(cidr, vni, vnet_id)`, or
    /// the failure to report.
    async fn allocate_new(
        &self,
        ctx: &Ctx,
        r: &Resource<Spec, Status>,
    ) -> std::result::Result<(String, i32, String), Outcome> {
        let fail = |msg: String, hint: Option<&str>| {
            Outcome::Failed(UserError::new(msg, hint.map(ToOwned::to_owned)))
        };
        let db_err = |e: sqlx::Error| fail(format!("allocation failed: {e}"), None);

        let chosen: Option<Ipv4Net> = match &r.spec.cidr {
            Some(want) => {
                let net: Ipv4Net = want
                    .parse()
                    .map_err(|_| fail(format!("`{want}` is not a valid CIDR"), None))?;
                if net.prefix_len() != 24 || net.network() != net.addr() {
                    return Err(fail(
                        format!("`{want}` is not a /24 network"),
                        Some("pick a whole-octet /24 inside the VPC range"),
                    ));
                }
                if !nephos_ipam::in_range(&ctx.range, &net) {
                    return Err(fail(
                        format!("`{want}` is outside the VPC range {}", ctx.range),
                        Some("pick a /24 from the address map"),
                    ));
                }
                Some(net)
            }
            None => None,
        };

        // A VNI must not collide with a VPC's VRF VNI (separate constraint).
        let vni_ok = |vni: i32| async move {
            sqlx::query_scalar::<_, bool>(
                "select not exists (select 1 from vpcs where vrf_vni = $1)",
            )
            .bind(vni)
            .fetch_one(&ctx.pool)
            .await
        };

        for _ in 0..8 {
            let cidr = match chosen {
                Some(n) => n,
                None => match self.next_free(ctx, r.spec.vni.is_none()).await {
                    Ok(Some(n)) => n,
                    Ok(None) => {
                        return Err(fail(
                            "no free /24 left in the VPC range".to_owned(),
                            Some("free an unused subnet or enlarge the VPC range"),
                        ));
                    }
                    Err(e) => return Err(db_err(e)),
                },
            };
            let vni = r.spec.vni.unwrap_or_else(|| third_octet(&cidr) as i32);
            if !vni_ok(vni).await.map_err(db_err)? {
                return Err(fail(
                    format!("VNI {vni} is used by a VPC"),
                    Some("pick another VNI"),
                ));
            }
            let taken: Vec<String> = sqlx::query_scalar("select vnet_id from subnets")
                .fetch_all(&ctx.pool)
                .await
                .map_err(db_err)?;
            let Some(vnet_id) = pick_vnet_id(r.id, &taken) else {
                return Err(fail("no free VNet id".to_owned(), None));
            };
            let new = nephos_ipam::NewSubnet {
                id: r.id.as_uuid(),
                vpc_id: r.spec.vpc_id.as_uuid(),
                vni,
                vnet_id: &vnet_id,
            };
            match nephos_ipam::allocate_subnet_at(&ctx.pool, ctx.range, &new, cidr).await {
                Ok(got) => {
                    // Read back what the row holds (a concurrent retry of
                    // this same subnet may have inserted it first).
                    let row: (String, i32, String) = sqlx::query_as(
                        "select cidr::text, vni, vnet_id from subnets where id = $1",
                    )
                    .bind(r.id.as_uuid())
                    .fetch_one(&ctx.pool)
                    .await
                    .map_err(db_err)?;
                    debug_assert_eq!(row.0, got.to_string());
                    return Ok(row);
                }
                // The user's choice is gone: tell them.
                Err(nephos_ipam::Error::SubnetTaken(_)) if chosen.is_some() => {
                    return Err(fail(
                        format!("`{cidr}` is already allocated"),
                        Some("pick another free /24 from the address map"),
                    ));
                }
                // "Next free" lost a race (or a VNet id did): pick again.
                Err(nephos_ipam::Error::SubnetTaken(_) | nephos_ipam::Error::VnetIdTaken(_)) => {}
                // A derived VNI lost a race with someone's chosen one: the
                // next pick skips that /24.
                Err(nephos_ipam::Error::VniTaken(_))
                    if chosen.is_none() && r.spec.vni.is_none() => {}
                Err(nephos_ipam::Error::VniTaken(vni)) => {
                    return Err(fail(
                        format!("VNI {vni} is already in use"),
                        Some("pick another VNI"),
                    ));
                }
                Err(e) => return Err(fail(format!("allocation failed: {e}"), None)),
            }
        }
        Err(fail("allocation kept racing; try again".to_owned(), None))
    }

    /// The lowest free /24 in `ctx.range` at or above the reserved octets.
    /// `Ok(None)` when exhausted; database errors are reported, never read
    /// as "full".
    ///
    /// With `derived_vni` the VNI will be the /24's third octet, so a /24 whose
    /// octet is already another subnet's (chosen) VNI, or a VPC's VRF VNI, is
    /// skipped and the next /24 is used.
    async fn next_free(
        &self,
        ctx: &Ctx,
        derived_vni: bool,
    ) -> std::result::Result<Option<Ipv4Net>, sqlx::Error> {
        let base = ctx.range.addr();
        let [a, b, _, _] = base.octets();
        let used: Vec<String> = sqlx::query_scalar("select cidr::text from subnets")
            .fetch_all(&ctx.pool)
            .await?;
        let used_vnis: Vec<i32> = if derived_vni {
            sqlx::query_scalar(
                "select vni from subnets union select vrf_vni from vpcs where vrf_vni is not null",
            )
            .fetch_all(&ctx.pool)
            .await?
        } else {
            Vec::new()
        };
        let mut used_octets = std::collections::BTreeSet::new();
        for cidr in &used {
            if let Ok(n) = cidr.parse::<Ipv4Net>()
                && n.prefix_len() == 24
            {
                used_octets.insert(n.addr().octets()[2]);
            }
        }
        for octet in RESERVED_OCTETS..=255u8 {
            if used_octets.contains(&octet) || used_vnis.contains(&i32::from(octet)) {
                continue;
            }
            let net = Ipv4Net::new_assert(Ipv4Addr::new(a, b, octet, 0), 24);
            if nephos_ipam::in_range(&ctx.range, &net) {
                return Ok(Some(net));
            }
        }
        Ok(None)
    }
}

/// Write `subnets.internet_access` (only when it differs, so repeating it
/// changes nothing).
async fn sync_internet_access(
    ctx: &Ctx,
    id: ResourceId,
    snat: bool,
) -> std::result::Result<(), sqlx::Error> {
    sqlx::query(
        "update subnets set internet_access = $1 \
          where id = $2 and internet_access is distinct from $1",
    )
    .bind(snat)
    .bind(id.as_uuid())
    .execute(&ctx.pool)
    .await?;
    Ok(())
}

/// A free VNet id: [`nephos_ipam::derive_vnet_id`] — `nx` plus six hex
/// characters from the random tail of the UUIDv7, the first candidate not in
/// `taken` (SDN ids are at most 8 characters, NET-08). The API's spec store
/// derives the same id for the row it writes (issue #188).
fn pick_vnet_id(id: ResourceId, taken: &[String]) -> Option<String> {
    nephos_ipam::derive_vnet_id(id.as_uuid(), taken)
}

/// The VNI derived from a /24's third octet: unique because each /24 is
/// allocated at most once (NET-06, NET-10).
fn third_octet(cidr: &Ipv4Net) -> u32 {
    u32::from(cidr.addr().octets()[2])
}

/// The gateway of a /24: the first host address, `.1` (NET-02).
fn gateway_of(cidr: &Ipv4Net) -> Ipv4Addr {
    Ipv4Addr::from(u32::from(cidr.addr()) + 1)
}

#[cfg(test)]
mod tests;
