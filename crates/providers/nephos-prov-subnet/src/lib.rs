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
            if !in_range(ctx.range, &net) {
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
                if !in_range(ctx.range, &net) {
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
            if in_range(ctx.range, &net) {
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

/// A free VNet id: `nx` plus six hex characters from the random tail of the
/// UUIDv7 (its head is a millisecond timestamp, so ids created close
/// together would share it). Candidates slide back through the random part;
/// the first one not in `taken` wins, so the same inputs give the same id
/// (SDN ids are at most 8 characters, NET-08).
fn pick_vnet_id(id: ResourceId, taken: &[String]) -> Option<String> {
    let hex = id.as_uuid().simple().to_string();
    (0..=10usize)
        .map(|offset| format!("nx{}", &hex[26 - offset..32 - offset]))
        .find(|c| !taken.contains(c))
}

/// Whether `cidr` sits inside `range` (used to reject a user-chosen /24
/// outside the VPC range).
fn in_range(range: Ipv4Net, cidr: &Ipv4Net) -> bool {
    let rlo = u32::from(range.addr());
    let rhi = rlo | (u32::MAX >> u32::from(range.prefix_len()));
    let clo = u32::from(cidr.addr());
    let chi = clo | (u32::MAX >> u32::from(cidr.prefix_len()));
    clo >= rlo && chi <= rhi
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
mod tests {
    use super::*;
    use nephos_core::ids::ProjectId;
    use nephos_core::ids::UserId;
    use nephos_core::kinds::Kind;
    use nephos_core::resource::Phase;

    fn at(s: &str) -> OffsetDateTime {
        let format =
            time::macros::format_description!("[year]-[month]-[day]T[hour]:[minute]:[second]Z");
        let defaults = time::parsing::Parsed::new()
            .with_offset_hour(0)
            .expect("offset hour")
            .with_offset_minute_signed(0)
            .expect("offset minute");
        OffsetDateTime::parse_with_defaults(s.as_bytes(), &format, defaults).expect("time")
    }

    fn resource(spec: Spec, status: Status, now: OffsetDateTime) -> Resource<Spec, Status> {
        Resource::new(
            ResourceId::new(),
            ProjectId::new(),
            Kind::Subnet,
            "sub-1",
            None,
            spec,
            status,
            Some(UserId::new()),
            now,
        )
        .expect("valid resource")
    }

    #[test]
    fn gateway_is_first_host() {
        let net: Ipv4Net = "172.16.4.0/24".parse().unwrap();
        assert_eq!(gateway_of(&net), "172.16.4.1".parse::<Ipv4Addr>().unwrap());
    }

    #[test]
    fn third_octet_derives_vni() {
        let net: Ipv4Net = "172.16.4.0/24".parse().unwrap();
        assert_eq!(third_octet(&net), 4);
    }

    #[test]
    fn vnet_id_has_prefix_and_fits() {
        let id = pick_vnet_id(ResourceId::new(), &[]).unwrap();
        assert!(id.starts_with("nx"));
        assert!(id.len() <= 8);
    }

    #[test]
    fn vnet_id_probes_past_taken_candidates_deterministically() {
        let rid = ResourceId::new();
        let first = pick_vnet_id(rid, &[]).unwrap();
        let second = pick_vnet_id(rid, std::slice::from_ref(&first)).unwrap();
        assert_ne!(first, second);
        assert_eq!(pick_vnet_id(rid, &[]).unwrap(), first, "deterministic");
    }

    #[test]
    fn in_range_rejects_outsider() {
        let range: Ipv4Net = "172.16.0.0/16".parse().unwrap();
        let inside: Ipv4Net = "172.16.4.0/24".parse().unwrap();
        let outside: Ipv4Net = "10.0.0.0/24".parse().unwrap();
        assert!(in_range(range, &inside));
        assert!(!in_range(range, &outside));
    }

    /// A migrated test database, or `None` when no test Postgres is reachable.
    async fn setup() -> Option<(nephos_store::TestDatabase, sqlx::PgPool)> {
        let test = match nephos_store::TestDatabase::new().await {
            Ok(t) => t,
            Err(e) => {
                eprintln!("nephos-prov-subnet: no test Postgres: {e}");
                return None;
            }
        };
        let pool = nephos_store::Database::connect(test.url())
            .await
            .expect("migrate")
            .pool()
            .clone();
        Some((test, pool))
    }

    async fn insert_project_and_vpc(pool: &sqlx::PgPool) -> (uuid::Uuid, ResourceId) {
        let project = uuid::Uuid::now_v7();
        sqlx::query("insert into projects (id, name) values ($1, 'proj')")
            .bind(project)
            .execute(pool)
            .await
            .expect("project");
        let vpc_id = ResourceId::new();
        insert_resource(pool, project, vpc_id, "vpc", "vpc-1").await;
        sqlx::query(
            "insert into vpcs (id, kind, vrf_vni, sdn_zone) values ($1, 'vpc', 1000, 'nxaabbcc')",
        )
        .bind(vpc_id.as_uuid())
        .execute(pool)
        .await
        .expect("vpc");
        (project, vpc_id)
    }

    /// A `resources` row: `vpcs` and `subnets` rows have an FK on `(id, kind)`.
    async fn insert_resource(
        pool: &sqlx::PgPool,
        project: uuid::Uuid,
        id: ResourceId,
        kind: &str,
        name: &str,
    ) {
        sqlx::query("insert into resources (id, project_id, kind, name) values ($1, $2, $3, $4)")
            .bind(id.as_uuid())
            .bind(project)
            .bind(kind)
            .bind(name)
            .execute(pool)
            .await
            .expect("resource");
    }

    /// A subnet resource with its backing `resources` row.
    async fn subnet_resource(
        pool: &sqlx::PgPool,
        project: uuid::Uuid,
        name: &str,
        spec: Spec,
        now: OffsetDateTime,
    ) -> Resource<Spec, Status> {
        let mut r = resource(spec, Status::default(), now);
        r.project_id = ProjectId::from_uuid(project);
        r.name = name.to_owned();
        insert_resource(pool, project, r.id, "subnet", name).await;
        r
    }

    fn spec_for(vpc_id: ResourceId, cidr: Option<&str>) -> Spec {
        Spec {
            vpc_id,
            cidr: cidr.map(ToString::to_string),
            snat: true,
            vni: None,
        }
    }

    #[tokio::test]
    async fn full_reconcile_is_idempotent_and_creates_vnet_and_subnet() {
        let Some((_test, pool)) = setup().await else {
            return;
        };
        let (project, vpc_id) = insert_project_and_vpc(&pool).await;
        let provider = SubnetProvider;
        let sdn = FakeSdn::new();
        let ctx = Ctx {
            pool: pool.clone(),
            sdn: Box::new(sdn.clone()),
            range: "172.16.0.0/16".parse().unwrap(),
        };
        let mut r = subnet_resource(
            &pool,
            project,
            "sub-1",
            spec_for(vpc_id, None),
            at("2026-12-06T08:00:00Z"),
        )
        .await;

        // First run: allocate, then stage VNet + subnet, then apply and Ready.
        let mut step_count = 0;
        for _ in 0..10 {
            match provider.reconcile(&ctx, &mut r).await {
                Outcome::Done => break,
                Outcome::Progress(_) => {
                    step_count += 1;
                }
                Outcome::Wait(..) => {}
                other => panic!("unexpected outcome {other:?}"),
            }
        }
        assert!(step_count >= 3, "allocate, vnet, subnet steps ran");
        assert!(r.is_current());
        assert_eq!(r.phase, Phase::Ready);
        let cidr = r.status.cidr.as_deref().unwrap().to_owned();
        let vni = r.status.vni.unwrap();
        let vnet_id = r.status.vnet_id.as_deref().unwrap().to_owned();
        assert!(r.status.vnet_created);
        assert!(r.status.subnet_created);
        assert!(r.status.snat);
        assert!(sdn.applied(), "SDN apply was staged");
        assert!(
            sdn.vnets()
                .iter()
                .any(|(_, id, v, _)| id == &vnet_id && *v == vni as u32)
        );
        assert!(
            sdn.subnets()
                .iter()
                .any(|(v, c, _)| v == &vnet_id && c == &cidr)
        );

        // Second run: already at spec, nothing happens again (ARC-03).
        let applied = sdn.applied_count();
        let before = r.clone();
        assert_eq!(provider.reconcile(&ctx, &mut r).await, Outcome::Done);
        assert_eq!(provider.reconcile(&ctx, &mut r).await, Outcome::Done);
        assert_eq!(r, before);
        assert_eq!(sdn.applied_count(), applied, "no second apply");

        // VNet and subnet were staged only once each.
        let vnets = sdn.vnets();
        assert_eq!(
            vnets.iter().filter(|(_, id, _, _)| id == &vnet_id).count(),
            1,
            "vnet staged once"
        );
    }

    #[tokio::test]
    async fn two_subnets_get_non_overlapping_blocks() {
        let Some((_test, pool)) = setup().await else {
            return;
        };
        let (project, vpc_id) = insert_project_and_vpc(&pool).await;
        let provider = SubnetProvider;
        let sdn = FakeSdn::new();
        let ctx = Ctx {
            pool: pool.clone(),
            sdn: Box::new(sdn.clone()),
            range: "172.16.0.0/16".parse().unwrap(),
        };

        let mut r1 = subnet_resource(
            &pool,
            project,
            "sub-2",
            spec_for(vpc_id, None),
            at("2026-12-06T08:00:00Z"),
        )
        .await;
        let mut r2 = subnet_resource(
            &pool,
            project,
            "sub-3",
            spec_for(vpc_id, None),
            at("2026-12-06T08:00:01Z"),
        )
        .await;
        for r in [&mut r1, &mut r2] {
            for _ in 0..10 {
                if matches!(provider.reconcile(&ctx, r).await, Outcome::Done) {
                    break;
                }
            }
        }
        let c1 = r1.status.cidr.as_deref().unwrap().to_owned();
        let c2 = r2.status.cidr.as_deref().unwrap().to_owned();
        assert_ne!(c1, c2, "two subnets must not overlap");
        let n1: Ipv4Net = c1.parse().unwrap();
        let n2: Ipv4Net = c2.parse().unwrap();
        assert!(n1.addr().octets()[2] >= RESERVED_OCTETS, "not reserved");
        assert!(n2.addr().octets()[2] >= RESERVED_OCTETS, "not reserved");
        // VNIs differ too (derived from third octet).
        assert_ne!(r1.status.vni, r2.status.vni);
    }

    #[tokio::test]
    async fn chosen_free_block_is_honored() {
        let Some((_test, pool)) = setup().await else {
            return;
        };
        let (project, vpc_id) = insert_project_and_vpc(&pool).await;
        let provider = SubnetProvider;
        let sdn = FakeSdn::new();
        let ctx = Ctx {
            pool: pool.clone(),
            sdn: Box::new(sdn.clone()),
            range: "172.16.0.0/16".parse().unwrap(),
        };
        let mut r = subnet_resource(
            &pool,
            project,
            "sub-11",
            spec_for(vpc_id, Some("172.16.10.0/24")),
            at("2026-12-06T08:00:00Z"),
        )
        .await;
        for _ in 0..10 {
            if matches!(provider.reconcile(&ctx, &mut r).await, Outcome::Done) {
                break;
            }
        }
        assert_eq!(r.status.cidr.as_deref().unwrap(), "172.16.10.0/24");
        assert_eq!(r.status.vni, Some(10));
    }

    #[tokio::test]
    async fn chosen_taken_block_is_rejected() {
        let Some((_test, pool)) = setup().await else {
            return;
        };
        let (project, vpc_id) = insert_project_and_vpc(&pool).await;
        let provider = SubnetProvider;
        let sdn = FakeSdn::new();
        let ctx = Ctx {
            pool: pool.clone(),
            sdn: Box::new(sdn.clone()),
            range: "172.16.0.0/16".parse().unwrap(),
        };
        // First subnet takes 172.16.10.0/24.
        let mut r1 = subnet_resource(
            &pool,
            project,
            "sub-12",
            spec_for(vpc_id, Some("172.16.10.0/24")),
            at("2026-12-06T08:00:00Z"),
        )
        .await;
        for _ in 0..10 {
            if matches!(provider.reconcile(&ctx, &mut r1).await, Outcome::Done) {
                break;
            }
        }
        // Second subnet asks for the same block: rejected.
        let mut r2 = subnet_resource(
            &pool,
            project,
            "sub-13",
            spec_for(vpc_id, Some("172.16.10.0/24")),
            at("2026-12-06T08:00:01Z"),
        )
        .await;
        let mut got_error = false;
        for _ in 0..10 {
            match provider.reconcile(&ctx, &mut r2).await {
                Outcome::Done => break,
                Outcome::Failed(_) => {
                    got_error = true;
                    break;
                }
                Outcome::Progress(_) => {}
                Outcome::Wait(_, _) => {}
            }
        }
        assert!(got_error, "the taken block must be refused");
    }

    fn ctx_for(pool: &sqlx::PgPool, sdn: &FakeSdn) -> Ctx {
        Ctx {
            pool: pool.clone(),
            sdn: Box::new(sdn.clone()),
            range: "172.16.0.0/16".parse().unwrap(),
        }
    }

    async fn run(provider: &SubnetProvider, ctx: &Ctx, r: &mut Resource<Spec, Status>) {
        for _ in 0..12 {
            if matches!(provider.reconcile(ctx, r).await, Outcome::Done) {
                return;
            }
        }
        panic!("did not settle");
    }

    #[tokio::test]
    async fn retry_after_lost_status_write_adopts_the_held_row() {
        let Some((_test, pool)) = setup().await else {
            return;
        };
        let (project, vpc_id) = insert_project_and_vpc(&pool).await;
        let provider = SubnetProvider;
        let sdn = FakeSdn::new();
        let ctx = ctx_for(&pool, &sdn);
        let mut r = subnet_resource(
            &pool,
            project,
            "sub-1",
            spec_for(vpc_id, None),
            at("2026-12-06T08:00:00Z"),
        )
        .await;
        assert!(matches!(
            provider.reconcile(&ctx, &mut r).await,
            Outcome::Progress(_)
        ));
        let first = r.status.clone();
        // Another subnet is created meanwhile, then the status write is lost.
        let mut other = subnet_resource(
            &pool,
            project,
            "sub-2",
            spec_for(vpc_id, None),
            at("2026-12-06T08:00:01Z"),
        )
        .await;
        run(&provider, &ctx, &mut other).await;
        r.status = Status::default();
        assert!(matches!(
            provider.reconcile(&ctx, &mut r).await,
            Outcome::Progress(_)
        ));
        assert_eq!(r.status, first, "the held /24, VNI and VNet id are adopted");
    }

    #[tokio::test]
    async fn chosen_vni_is_honored_without_a_cidr() {
        let Some((_test, pool)) = setup().await else {
            return;
        };
        let (project, vpc_id) = insert_project_and_vpc(&pool).await;
        let sdn = FakeSdn::new();
        let ctx = ctx_for(&pool, &sdn);
        let mut spec = spec_for(vpc_id, None);
        spec.vni = Some(5000);
        let mut r =
            subnet_resource(&pool, project, "sub-1", spec, at("2026-12-06T08:00:00Z")).await;
        run(&SubnetProvider, &ctx, &mut r).await;
        assert_eq!(r.status.vni, Some(5000));
    }

    #[tokio::test]
    async fn vni_of_a_vpc_is_refused() {
        let Some((_test, pool)) = setup().await else {
            return;
        };
        let (project, vpc_id) = insert_project_and_vpc(&pool).await; // vrf_vni 1000
        let sdn = FakeSdn::new();
        let ctx = ctx_for(&pool, &sdn);
        let mut spec = spec_for(vpc_id, None);
        spec.vni = Some(1000);
        let mut r =
            subnet_resource(&pool, project, "sub-1", spec, at("2026-12-06T08:00:00Z")).await;
        assert!(matches!(
            SubnetProvider.reconcile(&ctx, &mut r).await,
            Outcome::Failed(_)
        ));
    }

    #[tokio::test]
    async fn snat_change_reaches_the_sdn() {
        let Some((_test, pool)) = setup().await else {
            return;
        };
        let (project, vpc_id) = insert_project_and_vpc(&pool).await;
        let sdn = FakeSdn::new();
        let ctx = ctx_for(&pool, &sdn);
        let mut r = subnet_resource(
            &pool,
            project,
            "sub-1",
            spec_for(vpc_id, None),
            at("2026-12-06T08:00:00Z"),
        )
        .await;
        run(&SubnetProvider, &ctx, &mut r).await;
        assert!(sdn.subnets()[0].2, "created with snat on");
        r.spec.snat = false;
        run(&SubnetProvider, &ctx, &mut r).await;
        assert!(!sdn.subnets()[0].2, "snat switched off in the SDN");
        assert!(!r.status.snat);
        assert_eq!(sdn.subnets().len(), 1);
        assert_eq!(sdn.subnet_deletes(), 0, "updated in place, never deleted");
        assert!(!internet_access(&pool, r.id).await, "column follows snat");
        // and back on, twice over
        r.spec.snat = true;
        run(&SubnetProvider, &ctx, &mut r).await;
        let settled = r.clone();
        run(&SubnetProvider, &ctx, &mut r).await;
        assert_eq!(r, settled);
        assert!(sdn.subnets()[0].2);
        assert_eq!(sdn.subnet_deletes(), 0);
        assert!(internet_access(&pool, r.id).await);
    }

    #[tokio::test]
    async fn delete_removes_by_lookup_applies_and_is_idempotent() {
        let Some((_test, pool)) = setup().await else {
            return;
        };
        let (project, vpc_id) = insert_project_and_vpc(&pool).await;
        let sdn = FakeSdn::new();
        let ctx = ctx_for(&pool, &sdn);
        let mut r = subnet_resource(
            &pool,
            project,
            "sub-1",
            spec_for(vpc_id, None),
            at("2026-12-06T08:00:00Z"),
        )
        .await;
        run(&SubnetProvider, &ctx, &mut r).await;
        // The create flags were lost: delete must still find the objects.
        r.status.vnet_created = false;
        r.status.subnet_created = false;
        for _ in 0..2 {
            for _ in 0..8 {
                if matches!(SubnetProvider.delete(&ctx, &mut r).await, Outcome::Done) {
                    break;
                }
            }
            assert!(sdn.vnets().is_empty());
            assert!(sdn.subnets().is_empty());
        }
        assert!(sdn.applied_count() >= 2, "removal was applied");
    }

    #[tokio::test]
    async fn snat_toggle_not_missed_when_subnet_created_lost() {
        // Simulate a crash that lost the `subnet_created` flag (and with it
        // the recorded `snat`) after the subnet already exists in the SDN.
        // Step 3 must adopt the existing subnet without pretending its SNAT is
        // already the desired one, so step 4 still performs the toggle.
        let Some((_test, pool)) = setup().await else {
            return;
        };
        let (project, vpc_id) = insert_project_and_vpc(&pool).await;
        let sdn = FakeSdn::new();
        let ctx = ctx_for(&pool, &sdn);
        let mut r = subnet_resource(
            &pool,
            project,
            "sub-1",
            spec_for(vpc_id, None),
            at("2026-12-06T08:00:00Z"),
        )
        .await;
        run(&SubnetProvider, &ctx, &mut r).await;
        assert!(sdn.subnets()[0].2, "created with snat on");

        // Flip the desired SNAT and lose the recorded flags, as a crash would.
        r.spec.snat = false;
        r.status.subnet_created = false;
        r.status.snat = true; // stale: claims the switch already happened

        run(&SubnetProvider, &ctx, &mut r).await;
        // The real SDN subnet must reflect the new flag, not the stale status.
        assert!(
            !sdn.subnets()[0].2,
            "snat switched off in the SDN even though flags were lost"
        );
        assert!(!r.status.snat, "status.snat reconciled to the spec");
    }

    #[tokio::test]
    async fn delete_rebuilds_targets_from_db_when_status_lost() {
        // A subnet was created, then its status lost `vnet_id`/`cidr`. Delete
        // must re-read the targets from the `subnets` row and remove the VNet
        // instead of returning `Done` and orphaning it.
        let Some((_test, pool)) = setup().await else {
            return;
        };
        let (project, vpc_id) = insert_project_and_vpc(&pool).await;
        let sdn = FakeSdn::new();
        let ctx = ctx_for(&pool, &sdn);
        let mut r = subnet_resource(
            &pool,
            project,
            "sub-1",
            spec_for(vpc_id, None),
            at("2026-12-06T08:00:00Z"),
        )
        .await;
        run(&SubnetProvider, &ctx, &mut r).await;
        let vnet_id = r.status.vnet_id.clone().expect("vnet id");
        assert!(!sdn.vnets().is_empty(), "VNet staged");
        assert!(!sdn.subnets().is_empty(), "subnet staged");

        // Lose the status identifiers (and the create/apply flags).
        r.status.vnet_id = None;
        r.status.cidr = None;
        r.status.vnet_created = false;
        r.status.subnet_created = false;
        r.status.needs_apply = false;

        let mut done = false;
        for _ in 0..10 {
            if matches!(SubnetProvider.delete(&ctx, &mut r).await, Outcome::Done) {
                done = true;
                break;
            }
        }
        assert!(done, "delete should settle to Done");
        assert!(
            sdn.vnets().iter().all(|(_, id, _, _)| id != &vnet_id),
            "VNet must be removed, not orphaned"
        );
        assert!(
            sdn.subnets().iter().all(|(v, _, _)| v != &vnet_id),
            "subnet must be removed"
        );
        assert!(sdn.applied_count() >= 1, "removal must be applied");
    }

    async fn internet_access(pool: &sqlx::PgPool, id: ResourceId) -> bool {
        sqlx::query_scalar("select internet_access from subnets where id = $1")
            .bind(id.as_uuid())
            .fetch_one(pool)
            .await
            .expect("internet_access")
    }

    async fn new_subnet(
        pool: &sqlx::PgPool,
        project: uuid::Uuid,
        name: &str,
        spec: Spec,
    ) -> Resource<Spec, Status> {
        subnet_resource(pool, project, name, spec, at("2026-12-06T08:00:00Z")).await
    }

    #[tokio::test]
    async fn ready_is_marked_only_after_the_apply_task_finished() {
        let Some((_test, pool)) = setup().await else {
            return;
        };
        let (project, vpc_id) = insert_project_and_vpc(&pool).await;
        let sdn = FakeSdn::new();
        let ctx = ctx_for(&pool, &sdn);
        let mut r = new_subnet(&pool, project, "sub-1", spec_for(vpc_id, None)).await;
        sdn.apply_runs_for(2);
        let mut waits = 0;
        loop {
            match SubnetProvider.reconcile(&ctx, &mut r).await {
                Outcome::Done => break,
                Outcome::Wait(..) => {
                    waits += 1;
                    assert_ne!(r.phase, Phase::Ready, "not Ready while the task runs");
                    assert!(!r.is_current());
                }
                Outcome::Progress(_) => {}
                other => panic!("unexpected outcome {other:?}"),
            }
        }
        assert_eq!(waits, 3, "one wait for the issue, two for the running task");
        assert_eq!(sdn.applied_count(), 1, "the task is kept, not re-issued");
        assert_eq!(r.phase, Phase::Ready);
        assert!(r.status.apply_task.is_none() && !r.status.needs_apply);
        let settled = r.clone();
        assert_eq!(SubnetProvider.reconcile(&ctx, &mut r).await, Outcome::Done);
        assert_eq!(r, settled);
        assert_eq!(sdn.applied_count(), 1);
    }

    #[tokio::test]
    async fn a_failed_apply_task_is_reported_and_applied_again_on_retry() {
        let Some((_test, pool)) = setup().await else {
            return;
        };
        let (project, vpc_id) = insert_project_and_vpc(&pool).await;
        let sdn = FakeSdn::new();
        let ctx = ctx_for(&pool, &sdn);
        let mut r = new_subnet(&pool, project, "sub-1", spec_for(vpc_id, None)).await;
        sdn.apply_task_fails(true);
        let mut failed = false;
        for _ in 0..12 {
            match SubnetProvider.reconcile(&ctx, &mut r).await {
                Outcome::Failed(_) => {
                    failed = true;
                    break;
                }
                Outcome::Done => panic!("Ready despite a failed apply"),
                _ => {}
            }
        }
        assert!(failed);
        assert!(r.status.needs_apply && r.status.apply_task.is_none());
        sdn.apply_task_fails(false);
        run(&SubnetProvider, &ctx, &mut r).await;
        assert_eq!(r.phase, Phase::Ready);
        assert_eq!(sdn.applied_count(), 2);
    }

    #[tokio::test]
    async fn a_failing_recreate_waits_instead_of_failing() {
        let Some((_test, pool)) = setup().await else {
            return;
        };
        let (project, vpc_id) = insert_project_and_vpc(&pool).await;
        let sdn = FakeSdn::new();
        let ctx = ctx_for(&pool, &sdn);
        let mut r = new_subnet(&pool, project, "sub-1", spec_for(vpc_id, None)).await;
        run(&SubnetProvider, &ctx, &mut r).await;
        // the subnet vanishes, then the flag flips and Proxmox refuses
        let (vnet, cidr) = (
            r.status.vnet_id.clone().unwrap(),
            r.status.cidr.clone().unwrap(),
        );
        sdn.remove_subnet(&vnet, &cidr);
        sdn.fail_ensure_subnet(true);
        r.spec.snat = false;
        for _ in 0..4 {
            let out = SubnetProvider.reconcile(&ctx, &mut r).await;
            assert!(
                matches!(out, Outcome::Progress(_) | Outcome::Wait(..)),
                "never Failed, got {out:?}"
            );
        }
        assert!(matches!(
            SubnetProvider.reconcile(&ctx, &mut r).await,
            Outcome::Wait(..)
        ));
        // Proxmox recovers: the subnet is back with the new flag
        sdn.fail_ensure_subnet(false);
        run(&SubnetProvider, &ctx, &mut r).await;
        assert_eq!(sdn.subnets(), vec![(vnet, cidr, false)]);
        assert!(!r.status.recreating && !r.status.snat);
        assert_eq!(r.phase, Phase::Ready);
    }

    #[tokio::test]
    async fn internet_access_is_written_and_a_lost_write_is_repaired() {
        let Some((_test, pool)) = setup().await else {
            return;
        };
        let (project, vpc_id) = insert_project_and_vpc(&pool).await;
        let sdn = FakeSdn::new();
        let ctx = ctx_for(&pool, &sdn);
        let mut spec = spec_for(vpc_id, None);
        spec.snat = false;
        let mut r = new_subnet(&pool, project, "sub-1", spec).await;
        run(&SubnetProvider, &ctx, &mut r).await;
        assert!(!internet_access(&pool, r.id).await, "private subnet");
        sqlx::query("update subnets set internet_access = true where id = $1")
            .bind(r.id.as_uuid())
            .execute(&pool)
            .await
            .expect("tamper");
        run(&SubnetProvider, &ctx, &mut r).await;
        assert!(
            !internet_access(&pool, r.id).await,
            "back in step with status.snat"
        );
    }

    #[tokio::test]
    async fn delete_applies_the_removal_even_when_the_status_write_was_lost() {
        let Some((_test, pool)) = setup().await else {
            return;
        };
        let (project, vpc_id) = insert_project_and_vpc(&pool).await;
        let sdn = FakeSdn::new();
        let ctx = ctx_for(&pool, &sdn);
        let mut r = new_subnet(&pool, project, "sub-1", spec_for(vpc_id, None)).await;
        run(&SubnetProvider, &ctx, &mut r).await;
        let before = r.status.clone();
        // delete the VNet and subnet, then lose everything the status learned
        let (vnet, cidr) = (
            r.status.vnet_id.clone().unwrap(),
            r.status.cidr.clone().unwrap(),
        );
        assert!(sdn.delete_subnet(&vnet, &cidr).await.unwrap());
        assert!(sdn.delete_vnet(&vnet).await.unwrap());
        let applied = sdn.applied_count();
        r.status = before;
        r.status.needs_apply = false;
        r.status.apply_task = None;
        r.status.removal_applied = false;
        let mut done = false;
        for _ in 0..8 {
            if matches!(SubnetProvider.delete(&ctx, &mut r).await, Outcome::Done) {
                done = true;
                break;
            }
        }
        assert!(done);
        assert_eq!(sdn.applied_count(), applied + 1, "the removal is applied");
        // repeating is the same result and applies nothing more
        let settled = r.clone();
        assert_eq!(SubnetProvider.delete(&ctx, &mut r).await, Outcome::Done);
        assert_eq!(r, settled);
        assert_eq!(sdn.applied_count(), applied + 1);
    }

    #[tokio::test]
    async fn a_leftover_apply_task_does_not_count_as_the_removal_apply() {
        let Some((_test, pool)) = setup().await else {
            return;
        };
        let (project, vpc_id) = insert_project_and_vpc(&pool).await;
        let sdn = FakeSdn::new();
        let ctx = ctx_for(&pool, &sdn);
        let mut r = new_subnet(&pool, project, "sub-1", spec_for(vpc_id, None)).await;
        run(&SubnetProvider, &ctx, &mut r).await;
        // a create-time apply task is still recorded when the delete starts
        r.status.apply_task =
            Some("UPID:node-1:00000001:00000000:00000000:reloadnetwork::root@pam:".into());
        let lost = r.status.clone();
        // delete stages the subnet removal, then the status write is lost
        assert!(matches!(
            SubnetProvider.delete(&ctx, &mut r).await,
            Outcome::Progress(_)
        ));
        r.status = lost;
        let applied = sdn.applied_count();
        let mut done = false;
        for _ in 0..8 {
            if matches!(SubnetProvider.delete(&ctx, &mut r).await, Outcome::Done) {
                done = true;
                break;
            }
        }
        assert!(done);
        assert_eq!(sdn.applied_count(), applied + 1, "the removal is applied");
    }

    #[tokio::test]
    async fn derived_vni_that_collides_with_a_chosen_one_moves_to_the_next_block() {
        let Some((_test, pool)) = setup().await else {
            return;
        };
        let (project, vpc_id) = insert_project_and_vpc(&pool).await;
        let sdn = FakeSdn::new();
        let ctx = ctx_for(&pool, &sdn);
        // a far-away /24 with the chosen VNI 4: the one the first free /24
        // (172.16.4.0/24) would derive
        let mut spec = spec_for(vpc_id, Some("172.16.20.0/24"));
        spec.vni = Some(4);
        let mut a = new_subnet(&pool, project, "sub-a", spec).await;
        run(&SubnetProvider, &ctx, &mut a).await;
        let mut b = new_subnet(&pool, project, "sub-b", spec_for(vpc_id, None)).await;
        run(&SubnetProvider, &ctx, &mut b).await;
        assert_eq!(b.status.cidr.as_deref(), Some("172.16.5.0/24"));
        assert_eq!(b.status.vni, Some(5));
        assert_eq!(b.phase, Phase::Ready);
    }

    #[tokio::test]
    async fn validate_rejects_a_block_outside_the_vpc_range() {
        let Some((_test, pool)) = setup().await else {
            return;
        };
        let ctx = ctx_for(&pool, &FakeSdn::new());
        let ok = spec_for(ResourceId::new(), Some("172.16.10.0/24"));
        assert!(SubnetProvider.validate(&ctx, &ok, None).await.is_ok());
        let out = spec_for(ResourceId::new(), Some("10.0.5.0/24"));
        assert!(SubnetProvider.validate(&ctx, &out, None).await.is_err());
    }

    #[tokio::test]
    async fn validate_rejects_immutable_changes() {
        let Some((_test, pool)) = setup().await else {
            return;
        };
        let ctx = ctx_for(&pool, &FakeSdn::new());
        let old = spec_for(ResourceId::new(), Some("172.16.10.0/24"));
        let mut new = old.clone();
        new.snat = !new.snat;
        assert!(
            SubnetProvider
                .validate(&ctx, &new, Some(&old))
                .await
                .is_ok()
        );
        new.cidr = Some("172.16.11.0/24".to_owned());
        assert!(
            SubnetProvider
                .validate(&ctx, &new, Some(&old))
                .await
                .is_err()
        );
        let mut new = old.clone();
        new.vni = Some(77);
        assert!(
            SubnetProvider
                .validate(&ctx, &new, Some(&old))
                .await
                .is_err()
        );
        let mut new = old.clone();
        new.vpc_id = ResourceId::new();
        assert!(
            SubnetProvider
                .validate(&ctx, &new, Some(&old))
                .await
                .is_err()
        );
    }
}
