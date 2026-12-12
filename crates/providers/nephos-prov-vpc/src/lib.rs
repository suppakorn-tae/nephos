//! Provider for kind vpc: EVPN zone + VRF per VPC, short SDN IDs, several
//! VPCs per project (NET-01, NET-03, NET-04, NET-05, NET-08, NET-11, NET-14,
//! UC-14).
//! Every VPC becomes a Proxmox SDN `evpn` zone with its own VRF VXLAN ID.
//! The zone ID is a short SDN ID (`nx` + 6 hex chars) unique across the
//! cluster. The VRF VNI is unique per VPC. All steps are idempotent
//! (ARC-03): a retry finds the zone and VRF already allocated and adopts
//! them instead of creating duplicates.
//! IPAM integration: the VPC's address range (`VpcSpec::range`) is validated
//! as a /16 network; the actual per-VPC /24 allocation is the subnet
//! provider's job (issue #34). The API writes the `vpcs` row (VRF VNI + SDN
//! zone) inside its create transaction (issue #188); reconcile adopts it.
//! When the row is missing (a project's default VPC, created by the engine),
//! the provider derives the zone and allocates the VNI itself.
//! Once the zone is applied, the VPC's gateway becomes its child resource
//! (NET-11, ARC-08): the provider ensures it once, the engine reconciles it.

use std::time::Duration;

mod alloc;
mod gateway_child;
mod sdn;
mod tunnel;

use gateway_child::finish_ready;
pub use sdn::SdnClient;
use sdn::take_sdn_ticket;

use alloc::{allocate_vrf_vni, generate_sdn_zone_id, stored_vpcs_row, zones_taken};
use async_trait::async_trait;
use ipnet::Ipv4Net;
use nephos_core::error::{Error, Result};
use nephos_core::operation::StepOutcome;
use nephos_core::provider::{Outcome, Provider, Step, UserError, ValidationFailure, WaitReason};
use nephos_core::resource::{Resource, is_valid_name};
use pve_client::ZoneSpec;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use tracing::warn;
use utoipa::ToSchema;
use uuid::Uuid;

/// The EVPN controller that every zone references. It is cluster-wide and
/// pre-created; Nephos never creates or changes it.
const EVPN_CONTROLLER: &str = "evpn-controller-1";

/// Exit nodes for every VPC zone (NET-04, NET-12).
const EXIT_NODES: &[&str] = &["node-1", "node-2"];

/// Context handed to the provider on every reconcile call.
pub struct VpcCtx {
    /// Proxmox SDN client (zones, apply).
    pub sdn: Box<dyn SdnClient>,
    /// Database pool (VRF VNI uniqueness, IPAM integration). `None` in tests
    /// that do not allocate a VRF VNI.
    pub pool: Option<PgPool>,
    /// Secret store for Cloudflare credentials and tunnel tokens.
    pub secrets: Option<nephos_store::secrets::SecretStore>,
}

/// What the user asks for when creating a VPC.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct VpcSpec {
    /// User-visible name, unique per project
    /// (`^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$`).
    pub name: String,
    /// Optional preferred VPC range CIDR (e.g. `172.16.4.0/24`). `None` means
    /// the configured default range.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub range: Option<String>,
}

/// What is true about a VPC after it is applied.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct VpcStatus {
    /// Short SDN zone ID (`nx` + 6 hex chars), once the EVPN zone exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sdn_zone: Option<String>,
    /// VRF VNI, unique per VPC, once allocated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vrf_vni: Option<i32>,
    /// SDN apply ticket taken after staging the zone; the VPC is ready once
    /// `applied_seq >= apply_ticket` in the batched applier (AD-05).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub apply_ticket: Option<i64>,
    /// SDN delete ticket taken after removing the zone; delete finishes once
    /// `applied_seq >= delete_ticket`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delete_ticket: Option<i64>,
    /// Whether the SDN zone is applied and the VPC is ready.
    #[serde(default)]
    pub ready: bool,
    /// The gateway child's resource id, once the step after the apply has
    /// ensured it (NET-11): a resume skips the step with this record.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gateway_id: Option<Uuid>,
    /// Cloudflare tunnel provisioning status.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tunnel_status: Option<String>,
}

/// The VPC provider: moves a `vpc` resource toward its spec one step at a
/// time, safe to run any number of times (ARC-03).
pub struct VpcProvider;

#[async_trait]
impl Provider for VpcProvider {
    const KIND: &'static str = "vpc";

    type Spec = VpcSpec;
    type Status = VpcStatus;
    type Ctx = VpcCtx;

    /// Pure shape checks: name follows the resource naming rule and the
    /// optional range is a /16 network. Runs in the API before anything is
    /// saved.
    async fn validate(
        &self,
        _ctx: &Self::Ctx,
        new: &Self::Spec,
        _old: Option<&Self::Spec>,
    ) -> std::result::Result<(), ValidationFailure> {
        if !is_valid_name(&new.name) {
            return Err(ValidationFailure::new(
                "invalid VPC name",
                Some(
                    "use lowercase letters, digits and hyphens, starting and ending with a letter or digit"
                        .to_owned(),
                ),
            ));
        }
        if let Some(range) = &new.range
            && parse_vpc_range(range).is_err()
        {
            return Err(ValidationFailure::new(
                format!("invalid VPC range `{range}`"),
                Some("use a /16 network such as 172.16.0.0/16".to_owned()),
            ));
        }
        Ok(())
    }

    /// Move the real world one step toward the spec. Idempotent (ARC-03):
    /// a retry finds the VRF VNI and SDN zone already allocated and adopts
    /// them instead of creating duplicates.
    async fn reconcile(
        &self,
        ctx: &Self::Ctx,
        r: &mut Resource<Self::Spec, Self::Status>,
    ) -> Outcome {
        r.clear_error();

        // Step 0: the API may have written the `vpcs` row before the first
        // reconcile (issue #188): adopt the stored VRF VNI and SDN zone —
        // the row is the source of truth — instead of deriving and
        // allocating them. Without a row the provider allocates (steps 1-2),
        // as for a project's default VPC.
        if r.status.sdn_zone.is_none() || r.status.vrf_vni.is_none() {
            match stored_vpcs_row(ctx, r.id).await {
                Ok(Some((zone, vni))) => {
                    r.status.sdn_zone = Some(zone);
                    r.status.vrf_vni = Some(vni);
                    return Outcome::Progress(Step {
                        seq: 0,
                        name: "adopt-allocation",
                        outcome: StepOutcome::Ok,
                    });
                }
                Ok(None) => {}
                Err(e) => {
                    return Outcome::Failed(UserError::new(
                        format!("failed to read the vpcs row: {e}"),
                        Some("check the database and try again".to_owned()),
                    ));
                }
            }
        }

        // Step 1: assign a short SDN zone ID (nx + 6 hex chars, NET-08). It
        // comes first because the `vpcs` row is created with the zone and the
        // VRF VNI together (both columns are NOT NULL).
        let sdn_zone = match &r.status.sdn_zone {
            Some(z) => z.clone(),
            None => {
                let taken = match zones_taken(ctx.sdn.as_ref()).await {
                    Ok(t) => t,
                    Err(e) => {
                        return Outcome::Failed(UserError::new(
                            format!("failed to list SDN zones: {e}"),
                            Some("check Proxmox connectivity".to_owned()),
                        ));
                    }
                };
                match generate_sdn_zone_id(r.id, &taken) {
                    Ok(z) => {
                        r.status.sdn_zone = Some(z.clone());
                        return Outcome::Progress(Step {
                            seq: 0,
                            name: "assign-zone",
                            outcome: StepOutcome::Ok,
                        });
                    }
                    Err(e) => {
                        return Outcome::Failed(UserError::new(
                            format!("failed to generate SDN zone ID: {e}"),
                            Some("all short SDN IDs may be in use".to_owned()),
                        ));
                    }
                }
            }
        };

        // Step 2: allocate a VRF VNI (unique per VPC, NET-01) and persist the
        // `vpcs` row with it.
        let vrf_vni = match r.status.vrf_vni {
            Some(v) => v,
            None => match allocate_vrf_vni(ctx, r.id, &sdn_zone).await {
                Ok(v) => {
                    r.status.vrf_vni = Some(v);
                    return Outcome::Progress(Step {
                        seq: 1,
                        name: "allocate-vrf",
                        outcome: StepOutcome::Ok,
                    });
                }
                Err(e) => {
                    return Outcome::Failed(UserError::new(
                        format!("failed to allocate VRF VNI: {e}"),
                        Some("check the database and try again".to_owned()),
                    ));
                }
            },
        };

        // Step 3: create the EVPN zone with its own VRF (NET-01).
        let spec = ZoneSpec {
            id: sdn_zone.clone(),
            controller: EVPN_CONTROLLER.to_owned(),
            vrf_vxlan: vrf_vni as u32,
            exit_nodes: EXIT_NODES.iter().map(|s| s.to_string()).collect(),
            exit_node_primary: Some(EXIT_NODES[0].to_owned()),
            nodes: vec![],
        };
        match ctx.sdn.ensure_zone(&spec).await {
            Ok(created) => {
                if created {
                    return Outcome::Progress(Step {
                        seq: 2,
                        name: "create-zone",
                        outcome: StepOutcome::Ok,
                    });
                }
                // Zone already exists: adopt it. Verify its VRF matches.
                match ctx.sdn.list_zones().await {
                    Ok(zones) => {
                        if let Some(z) = zones.iter().find(|z| z.id == sdn_zone) {
                            if z.vrf_vxlan != Some(vrf_vni as u32) {
                                return Outcome::Failed(UserError::new(
                                    format!(
                                        "SDN zone `{sdn_zone}` exists with VRF VXLAN ID {:?}, not {}",
                                        z.vrf_vxlan, vrf_vni
                                    ),
                                    Some("the VRF VNI is already taken by another VPC".to_owned()),
                                ));
                            }
                        } else {
                            return Outcome::Failed(UserError::new(
                                format!("SDN zone `{sdn_zone}` disappeared"),
                                Some("recreate the VPC".to_owned()),
                            ));
                        }
                    }
                    Err(e) => {
                        return Outcome::Failed(UserError::new(
                            format!("failed to list SDN zones: {e}"),
                            Some("check Proxmox connectivity".to_owned()),
                        ));
                    }
                }
            }
            Err(e) => {
                return Outcome::Failed(UserError::new(
                    format!("failed to create SDN zone `{sdn_zone}`: {e}"),
                    Some("check Proxmox connectivity and the zone ID".to_owned()),
                ));
            }
        }

        // Step 4: wait for the batched SDN applier to apply the staged
        // changes (AD-05). After staging the zone we take an SDN apply
        // ticket; the VPC is ready once `applied_seq >= apply_ticket`. A
        // resume re-checks progress instead of re-issuing the apply (ARC-03).
        // Once ready, the gateway child step (NET-11) runs before Done.
        if r.status.ready {
            return finish_ready(ctx, r).await;
        }
        let Some(pool) = &ctx.pool else {
            return Outcome::Failed(UserError::new("no database for the SDN apply", None));
        };
        let ticket = match r.status.apply_ticket {
            Some(t) => t,
            None => match nephos_store::sdn_apply::request(pool).await {
                Ok(t) => {
                    r.status.apply_ticket = Some(t);
                    return Outcome::Wait(WaitReason::new("sdn apply"), Duration::from_secs(3));
                }
                Err(e) => {
                    warn!("failed to request an SDN apply ticket: {e}");
                    return Outcome::Wait(WaitReason::new("sdn apply"), Duration::from_secs(3));
                }
            },
        };
        match nephos_store::sdn_apply::progress(pool).await {
            Ok((applied, err)) => {
                if applied >= ticket {
                    r.status.ready = true;
                    return finish_ready(ctx, r).await;
                }
                let reason = err
                    .map(|e| format!("sdn apply failed, retrying: {e}"))
                    .unwrap_or_else(|| "sdn apply".to_owned());
                Outcome::Wait(WaitReason::new(reason), Duration::from_secs(3))
            }
            Err(e) => {
                warn!("failed to read SDN apply progress: {e}");
                Outcome::Wait(WaitReason::new("sdn apply"), Duration::from_secs(3))
            }
        }
    }

    /// Remove what this VPC created: delete the EVPN zone and release the
    /// VRF VNI. Children (subnets, gateway) are already gone (ARC-08).
    async fn delete(&self, ctx: &Self::Ctx, r: &mut Resource<Self::Spec, Self::Status>) -> Outcome {
        if tunnel::delete(ctx, r).await.is_err() {
            return Outcome::Failed(UserError::new(
                "failed to delete the Cloudflare tunnel",
                Some("check the Cloudflare connection and database, then retry".into()),
            ));
        }
        if let Some(zone) = &r.status.sdn_zone {
            match ctx.sdn.delete_zone(zone).await {
                Ok(true) => {
                    // Stage the removal: take a delete ticket and wait for the
                    // batched applier to apply it.
                    return take_sdn_ticket(ctx, &mut r.status.delete_ticket, "sdn apply").await;
                }
                Ok(false) => {} // already gone: fall through to wait for the apply
                Err(e) => {
                    return Outcome::Failed(UserError::new(
                        format!("failed to delete SDN zone `{zone}`: {e}"),
                        Some("check Proxmox connectivity".to_owned()),
                    ));
                }
            }
        }

        // The zone is gone (or was never staged): wait for the removal apply
        // to finish, then reset the status.
        if let Some(ticket) = r.status.delete_ticket {
            let Some(pool) = &ctx.pool else {
                return Outcome::Failed(UserError::new("no database for the SDN apply", None));
            };
            match nephos_store::sdn_apply::progress(pool).await {
                Ok((applied, err)) => {
                    if applied >= ticket {
                        r.status = VpcStatus::default();
                        return Outcome::Done;
                    }
                    let reason = err
                        .map(|e| format!("sdn apply failed, retrying: {e}"))
                        .unwrap_or_else(|| "sdn apply".to_owned());
                    return Outcome::Wait(WaitReason::new(reason), Duration::from_secs(3));
                }
                Err(e) => {
                    warn!("failed to read SDN apply progress: {e}");
                    return Outcome::Wait(WaitReason::new("sdn apply"), Duration::from_secs(3));
                }
            }
        }

        // Nothing staged and no ticket yet: take one now.
        take_sdn_ticket(ctx, &mut r.status.delete_ticket, "sdn apply").await
    }
}

/// Parses a VPC range CIDR as a /16 network with host bits zero.
fn parse_vpc_range(range: &str) -> Result<Ipv4Net> {
    let net: Ipv4Net = range
        .parse()
        .map_err(|_| Error::InvalidId(format!("invalid VPC range `{range}`")))?;
    if net.prefix_len() != 16 || net.network() != net.addr() {
        return Err(Error::InvalidId(format!(
            "VPC range `{range}` must be a /16 network with host bits zero"
        )));
    }
    Ok(net)
}

#[cfg(test)]
mod tests;
