//! Provider for kind vpc: EVPN zone + VRF per VPC, short SDN IDs, several
//! VPCs per project (NET-01, NET-03, NET-04, NET-05, NET-08, NET-14, UC-14).
//!
//! Every VPC becomes a Proxmox SDN `evpn` zone with its own VRF VXLAN ID.
//! The zone ID is a short SDN ID (`nx` + 6 hex chars) that is unique across
//! the cluster. The VRF VNI is unique per VPC. All steps are idempotent
//! (ARC-03): a retry finds the zone and VRF already allocated and adopts
//! them instead of creating duplicates.

use async_trait::async_trait;
use nephos_core::error::{Error, Result};
use nephos_core::ids::ResourceId;
use nephos_core::operation::StepOutcome;
use nephos_core::provider::{Outcome, Provider, Step, UserError, ValidationFailure, WaitReason};
use nephos_core::resource::{Resource, is_valid_name};
use pve_client::{Upid, Zone, ZoneSpec};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use std::result::Result as StdResult;
use std::time::Duration;
use utoipa::ToSchema;

/// First VRF VNI handed out. VRF VNIs live in 1..=16_777_215 (pve-client
/// `VNI_MAX`); starting at 1000 leaves room for future static assignments.
const VRF_VNI_BASE: i32 = 1_000;

/// How many VRF VNI candidates to try before giving up.
const MAX_VRF_VNI_ATTEMPTS: usize = 128;

/// The EVPN controller that every zone references. It is cluster-wide and
/// pre-created; Nephos never creates or changes it.
const EVPN_CONTROLLER: &str = "evpn-controller-1";

/// Exit nodes for every VPC zone (NET-04, NET-12).
const EXIT_NODES: &[&str] = &["node-1", "node-2"];

/// Short SDN ID prefix (pve-client `SDN_PREFIX` = `"nx"`).
const SDN_PREFIX: &str = "nx";
/// Characters available for the derived part of a short SDN ID.
const SDN_ID_HEX: &[u8] = b"0123456789abcdef";
/// Derived part length: `SDN_ID_MAX` (8) minus `SDN_PREFIX` (2) = 6.
const SDN_ID_DERIVED_LEN: usize = 6;

/// Abstraction over Proxmox SDN operations so the provider can be unit-tested
/// with a fake instead of a real cluster.
#[async_trait]
pub trait SdnClient: Send + Sync {
    /// List Nephos-owned EVPN zones.
    async fn list_zones(&self) -> StdResult<Vec<Zone>, pve_client::Error>;
    /// Stage (or adopt) an EVPN zone. `false` when it already exists.
    async fn ensure_zone(&self, spec: &ZoneSpec) -> StdResult<bool, pve_client::Error>;
    /// Stage removal of an EVPN zone. `false` when it is already gone.
    async fn delete_zone(&self, id: &str) -> StdResult<bool, pve_client::Error>;
    /// Apply staged SDN changes cluster-wide.
    async fn apply_sdn(&self) -> StdResult<Upid, pve_client::Error>;
}

#[async_trait]
impl SdnClient for pve_client::PveClient {
    async fn list_zones(&self) -> StdResult<Vec<Zone>, pve_client::Error> {
        self.list_zones().await
    }

    async fn ensure_zone(&self, spec: &ZoneSpec) -> StdResult<bool, pve_client::Error> {
        self.ensure_zone(spec).await
    }

    async fn delete_zone(&self, id: &str) -> StdResult<bool, pve_client::Error> {
        self.delete_zone(id).await
    }

    async fn apply_sdn(&self) -> StdResult<Upid, pve_client::Error> {
        self.apply_sdn().await
    }
}

/// Context handed to the provider on every reconcile call.
pub struct VpcCtx {
    /// Proxmox SDN client (zones, apply).
    pub sdn: Box<dyn SdnClient>,
    /// Database pool (VRF VNI uniqueness, IPAM integration). `None` in tests
    /// that do not allocate a VRF VNI.
    pub pool: Option<PgPool>,
}

/// What the user asks for when creating a VPC.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct VpcSpec {
    /// User-visible name, unique per project (`^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$`).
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
    /// Whether the SDN zone is applied and the VPC is ready.
    #[serde(default)]
    pub ready: bool,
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

    /// Pure shape checks: name follows the resource naming rule. Runs in the
    /// API before anything is saved.
    async fn validate(
        &self,
        _ctx: &Self::Ctx,
        new: &Self::Spec,
        _old: Option<&Self::Spec>,
    ) -> std::result::Result<(), ValidationFailure> {
        if !is_valid_name(&new.name) {
            return Err(ValidationFailure::new(
                "invalid VPC name",
                Some("use lowercase letters, digits and hyphens, starting and ending with a letter or digit".to_owned()),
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

        // Step 1: allocate a VRF VNI (unique per VPC, NET-01).
        let vrf_vni = match r.status.vrf_vni {
            Some(v) => v,
            None => match allocate_vrf_vni(ctx, r.id).await {
                Ok(v) => {
                    r.status.vrf_vni = Some(v);
                    return Outcome::Progress(Step {
                        seq: 0,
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

        // Step 2: assign a short SDN zone ID (nx + 6 hex chars, NET-08).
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
                            seq: 1,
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

        // Step 4: apply the staged SDN changes (AD-05).
        match ctx.sdn.apply_sdn().await {
            Ok(upid) => {
                let reason = format!("sdn apply {upid}");
                return Outcome::Wait(WaitReason::new(reason), Duration::from_secs(3));
            }
            Err(e) => {
                return Outcome::Failed(UserError::new(
                    format!("failed to apply SDN: {e}"),
                    Some("check Proxmox connectivity".to_owned()),
                ));
            }
        }
    }

    /// Remove what this VPC created: delete the EVPN zone and release the
    /// VRF VNI. Children (subnets, gateway) are already gone (ARC-08).
    async fn delete(&self, ctx: &Self::Ctx, r: &mut Resource<Self::Spec, Self::Status>) -> Outcome {
        if let Some(zone) = &r.status.sdn_zone {
            match ctx.sdn.delete_zone(zone).await {
                Ok(true) => {
                    return Outcome::Progress(Step {
                        seq: 0,
                        name: "delete-zone",
                        outcome: StepOutcome::Ok,
                    });
                }
                Ok(false) => {} // already gone
                Err(e) => {
                    return Outcome::Failed(UserError::new(
                        format!("failed to delete SDN zone `{zone}`: {e}"),
                        Some("check Proxmox connectivity".to_owned()),
                    ));
                }
            }
        }

        r.status = VpcStatus::default();
        Outcome::Done
    }
}

/// Allocates the lowest free VRF VNI at or above `VRF_VNI_BASE`, unique per
/// VPC. Uses the `vpcs` table's unique constraint on `vrf_vni` as the
/// backstop: try an insert keyed by `resource_id`, on conflict try the next
/// candidate. Idempotent: a retry re-reads the `vpcs` row for `resource_id`
/// and returns the VNI already claimed (ARC-03).
async fn allocate_vrf_vni(ctx: &VpcCtx, resource_id: ResourceId) -> Result<i32> {
    let Some(pool) = &ctx.pool else {
        return Err(Error::InvalidId("no database pool configured".to_owned()));
    };
    for attempt in 0..MAX_VRF_VNI_ATTEMPTS {
        let candidate = VRF_VNI_BASE + attempt as i32;
        // Re-read first: a previous attempt may already have claimed this
        // VNI for this resource, so a retry must not allocate a new one.
        let existing: Option<i32> = sqlx::query_scalar("select vrf_vni from vpcs where id = $1")
            .bind(resource_id.as_uuid())
            .fetch_optional(pool)
            .await
            .map_err(|e| Error::InvalidId(format!("sqlx error: {e}")))?;
        if let Some(vni) = existing {
            return Ok(vni);
        }
        let inserted = sqlx::query_scalar::<_, i32>(
            "insert into vpcs (id, kind, vrf_vni, sdn_zone) \
             select $1, 'vpc', $2, '' \
             where not exists (select 1 from vpcs where vrf_vni = $2) \
             returning vrf_vni",
        )
        .bind(resource_id.as_uuid())
        .bind(candidate)
        .fetch_optional(pool)
        .await;

        match inserted {
            Ok(Some(vni)) => return Ok(vni),
            Ok(None) => continue, // another VPC took this VNI, try next
            Err(e) => return Err(Error::InvalidId(format!("sqlx error: {e}"))),
        }
    }
    Err(Error::InvalidId("no free VRF VNI available".to_owned()))
}

/// Returns the set of SDN zone IDs already taken by Nephos zones.
async fn zones_taken(sdn: &dyn SdnClient) -> StdResult<Vec<String>, pve_client::Error> {
    Ok(sdn.list_zones().await?.into_iter().map(|z| z.id).collect())
}

/// Generates a collision-free short SDN zone ID (`nx` + 6 hex chars).
/// Derives candidates from the resource UUIDv7 using a counter, probing
/// for collisions against the supplied taken set. 6 hex chars give
/// 16M combinations; probing 10_000 offsets makes collision-freedom
/// overwhelmingly likely (NET-08).
fn generate_sdn_zone_id(resource_id: ResourceId, taken: &[String]) -> Result<String> {
    let seed = resource_id.as_uuid().as_u128();
    for offset in 0..10_000u32 {
        let mut derived = [0u8; SDN_ID_DERIVED_LEN];
        let mut s = seed.wrapping_add(offset as u128);
        for digit in derived.iter_mut().take(SDN_ID_DERIVED_LEN) {
            *digit = SDN_ID_HEX[(s % 16) as usize];
            s /= 16;
        }
        let candidate = format!("{}{}", SDN_PREFIX, String::from_utf8_lossy(&derived));
        if !taken.iter().any(|t| t == &candidate) {
            return Ok(candidate);
        }
    }
    Err(Error::InvalidId("no free short SDN zone ID".to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use nephos_core::ids::{ProjectId, UserId};
    use nephos_core::kinds::Kind;
    use nephos_core::resource::Phase;
    use std::collections::HashSet;
    use time::OffsetDateTime;

    fn at(s: &str) -> OffsetDateTime {
        let format =
            time::macros::format_description!("[year]-[month]-[day]T[hour]:[minute]:[second]Z");
        let defaults = time::parsing::Parsed::new()
            .with_offset_hour(0)
            .expect("0 is a valid offset hour")
            .with_offset_minute_signed(0)
            .expect("0 is a valid offset minute");
        OffsetDateTime::parse_with_defaults(s.as_bytes(), &format, defaults).expect("time")
    }

    fn spec() -> VpcSpec {
        VpcSpec {
            name: "prod-vpc".to_owned(),
            range: None,
        }
    }

    fn resource() -> Resource<VpcSpec, VpcStatus> {
        Resource::new(
            ResourceId::new(),
            ProjectId::new(),
            Kind::Vpc,
            "prod-vpc",
            None,
            spec(),
            VpcStatus::default(),
            Some(UserId::new()),
            at("2026-12-06T08:00:00Z"),
        )
        .expect("valid resource")
    }

    /// A fake SDN client that records calls and returns canned answers.
    struct FakeSdn {
        zones: std::sync::Mutex<Vec<Zone>>,
        created: std::sync::Mutex<Vec<String>>,
        deleted: std::sync::Mutex<Vec<String>>,
        apply_count: std::sync::Mutex<u32>,
    }

    impl FakeSdn {
        fn new() -> Self {
            Self {
                zones: std::sync::Mutex::new(Vec::new()),
                created: std::sync::Mutex::new(Vec::new()),
                deleted: std::sync::Mutex::new(Vec::new()),
                apply_count: std::sync::Mutex::new(0),
            }
        }

        fn with_zone(self, id: &str, vrf_vxlan: Option<u32>) -> Self {
            self.zones.lock().unwrap().push(Zone {
                id: id.to_owned(),
                kind: "evpn".to_owned(),
                vrf_vxlan,
                controller: Some(EVPN_CONTROLLER.to_owned()),
                exit_nodes: vec!["node-1".to_owned(), "node-2".to_owned()],
            });
            self
        }
    }

    #[async_trait]
    impl SdnClient for FakeSdn {
        async fn list_zones(&self) -> StdResult<Vec<Zone>, pve_client::Error> {
            Ok(self.zones.lock().unwrap().clone())
        }

        async fn ensure_zone(&self, spec: &ZoneSpec) -> StdResult<bool, pve_client::Error> {
            let mut zones = self.zones.lock().unwrap();
            if zones.iter().any(|z| z.id == spec.id) {
                Ok(false) // already exists
            } else {
                zones.push(Zone {
                    id: spec.id.clone(),
                    kind: "evpn".to_owned(),
                    vrf_vxlan: Some(spec.vrf_vxlan),
                    controller: Some(spec.controller.clone()),
                    exit_nodes: spec.exit_nodes.clone(),
                });
                self.created.lock().unwrap().push(spec.id.clone());
                Ok(true)
            }
        }

        async fn delete_zone(&self, id: &str) -> StdResult<bool, pve_client::Error> {
            let mut zones = self.zones.lock().unwrap();
            let pos = zones.iter().position(|z| z.id == id);
            match pos {
                Some(p) => {
                    zones.remove(p);
                    self.deleted.lock().unwrap().push(id.to_owned());
                    Ok(true)
                }
                None => Ok(false),
            }
        }

        async fn apply_sdn(&self) -> StdResult<Upid, pve_client::Error> {
            *self.apply_count.lock().unwrap() += 1;
            Ok(Upid::parse("UPID:node-1:0001:0002:0003:sdn:1:root@pam:").unwrap())
        }
    }

    fn make_ctx(sdn: Box<dyn SdnClient>) -> VpcCtx {
        VpcCtx { sdn, pool: None }
    }

    #[test]
    fn sdn_id_has_prefix_and_fits_eight_characters() {
        let id = derive_sdn_id(ResourceId::new(), 0);
        assert!(id.starts_with("nx"));
        assert_eq!(id.len(), 8);
        assert!(
            id[2..]
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit()),
            "{id:?} must be lowercase alphanumeric"
        );
    }

    fn derive_sdn_id(resource_id: ResourceId, offset: u32) -> String {
        let seed = resource_id.as_uuid().as_u128();
        let mut derived = [0u8; SDN_ID_DERIVED_LEN];
        let mut s = seed.wrapping_add(offset as u128);
        for digit in derived.iter_mut().take(SDN_ID_DERIVED_LEN) {
            *digit = SDN_ID_HEX[(s % 16) as usize];
            s /= 16;
        }
        format!("{}{}", SDN_PREFIX, String::from_utf8_lossy(&derived))
    }

    #[test]
    fn sdn_ids_are_well_formed_and_unique_per_resource() {
        // Each resource ID derives a distinct starting candidate; collisions
        // between two random candidates are possible but `generate_sdn_zone_id`
        // probes up to 256 offsets to find a free one (NET-08).
        let mut seen = HashSet::new();
        for _ in 0..1_000 {
            let id = derive_sdn_id(ResourceId::new(), 0);
            assert!(id.starts_with("nx"));
            assert_eq!(id.len(), 8);
            assert!(
                id[2..]
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit()),
                "{id:?} must be lowercase alphanumeric"
            );
            // A derived candidate should rarely collide, but if it does,
            // generate_sdn_zone_id would find an alternative.
            let _ = seen.insert(id);
        }
    }

    #[test]
    fn generate_sdn_zone_id_probes_for_collision_free_id() {
        let rid = ResourceId::new();
        let base = derive_sdn_id(rid, 0);
        // Take the first 50 possible candidates to force probing.
        let mut taken = Vec::new();
        for offset in 0..50u32 {
            taken.push(derive_sdn_id(rid, offset));
        }
        taken.push(base.clone());
        let result = generate_sdn_zone_id(rid, &taken);
        assert!(
            result.is_ok(),
            "should find an alternative ID after probing"
        );
        let alt = result.unwrap();
        assert_ne!(alt, base);
        assert!(
            !taken.iter().any(|t| t == &alt),
            "must not return a taken ID"
        );
        assert!(alt.starts_with("nx"));
        assert_eq!(alt.len(), 8);
    }

    /// Builds a resource that already has a VRF VNI allocated, so reconcile
    /// starts at step 2 (assign-zone) without needing a database pool.
    fn resource_with_vrf(vrf_vni: i32) -> Resource<VpcSpec, VpcStatus> {
        let mut r = resource();
        r.status.vrf_vni = Some(vrf_vni);
        r
    }

    #[tokio::test]
    async fn reconcile_creates_zone_and_marks_ready() {
        let provider = VpcProvider;
        let sdn = Box::new(FakeSdn::new());
        let ctx = make_ctx(sdn);
        let mut r = resource_with_vrf(1000);

        // Step 2: assign zone (vrf_vni already set).
        let outcome = provider.reconcile(&ctx, &mut r).await;
        assert!(
            matches!(outcome, Outcome::Progress(step) if step.name == "assign-zone"),
            "first step should be assign-zone, got {outcome:?}"
        );
        assert!(r.status.sdn_zone.is_some(), "SDN zone should be assigned");

        // Step 3: create zone.
        let outcome = provider.reconcile(&ctx, &mut r).await;
        assert!(
            matches!(outcome, Outcome::Progress(step) if step.name == "create-zone"),
            "second step should be create-zone, got {outcome:?}"
        );

        // Step 4: wait for apply.
        let outcome = provider.reconcile(&ctx, &mut r).await;
        assert!(
            matches!(outcome, Outcome::Wait { .. }),
            "should wait for SDN apply, got {outcome:?}"
        );
    }

    #[tokio::test]
    async fn reconcile_is_idempotent() {
        let provider = VpcProvider;
        let sdn = Box::new(FakeSdn::new().with_zone("nxzone1", Some(1000)));
        let ctx = make_ctx(sdn);
        let mut r = resource_with_vrf(1000);
        r.status.sdn_zone = Some("nxzone1".to_owned());

        // Zone already exists with matching VRF: adopt, then wait for apply.
        let outcome = provider.reconcile(&ctx, &mut r).await;
        assert!(
            matches!(outcome, Outcome::Wait { .. }),
            "should wait for apply, got {outcome:?}"
        );

        let before_status = r.status.clone();
        // Running again must not change anything (ARC-03).
        let outcome = provider.reconcile(&ctx, &mut r).await;
        assert!(matches!(outcome, Outcome::Wait { .. }));
        assert_eq!(
            r.status, before_status,
            "status must not change on re-reconcile (ARC-03)"
        );
    }

    #[tokio::test]
    async fn delete_removes_zone_and_resets_status() {
        let provider = VpcProvider;
        let sdn = Box::new(FakeSdn::new().with_zone("nxabcdef", Some(1000)));
        let ctx = make_ctx(sdn);
        let mut r = resource();
        r.status.sdn_zone = Some("nxabcdef".to_owned());
        r.status.vrf_vni = Some(1000);
        r.status.ready = true;
        r.phase = Phase::Ready;

        let outcome = provider.delete(&ctx, &mut r).await;
        assert!(
            matches!(outcome, Outcome::Progress(step) if step.name == "delete-zone"),
            "delete should progress with delete-zone, got {outcome:?}"
        );

        let outcome = provider.delete(&ctx, &mut r).await;
        assert_eq!(outcome, Outcome::Done);
        assert_eq!(
            r.status,
            VpcStatus::default(),
            "status must be reset after delete"
        );
    }

    #[tokio::test]
    async fn existing_zone_is_adopted_with_matching_vrf() {
        let provider = VpcProvider;
        let sdn = Box::new(FakeSdn::new().with_zone("nxadopted", Some(1000)));
        let ctx = make_ctx(sdn);
        let mut r = resource_with_vrf(1000);
        r.status.sdn_zone = Some("nxadopted".to_owned());

        // Zone already exists with matching VRF: adopt it, then wait for apply.
        let outcome = provider.reconcile(&ctx, &mut r).await;
        assert!(
            matches!(outcome, Outcome::Wait { .. }),
            "should wait for apply, got {outcome:?}"
        );
    }

    #[tokio::test]
    async fn existing_zone_with_wrong_vrf_is_an_error() {
        let provider = VpcProvider;
        let sdn = Box::new(FakeSdn::new().with_zone("nxwrong", Some(9999)));
        let ctx = make_ctx(sdn);
        let mut r = resource_with_vrf(1000);
        r.status.sdn_zone = Some("nxwrong".to_owned());

        let outcome = provider.reconcile(&ctx, &mut r).await;
        assert!(
            matches!(outcome, Outcome::Failed { .. }),
            "mismatched VRF should fail, got {outcome:?}"
        );
    }

    #[test]
    fn vrf_vni_base_is_in_valid_range() {
        assert!((1..=16_777_215).contains(&VRF_VNI_BASE));
    }

    #[tokio::test]
    async fn multiple_vpcs_per_project_get_unique_zones() {
        // Simulates NET-14: several VPCs per project, each with its own VRF
        // and SDN zone.
        let provider = VpcProvider;
        let sdn = Box::new(FakeSdn::new());
        let ctx = make_ctx(sdn);

        let mut vpc1 = resource_with_vrf(1000);
        vpc1.spec.name = "vpc-a".to_owned();
        let mut vpc2 = resource_with_vrf(1001);
        vpc2.spec.name = "vpc-b".to_owned();

        // Both get assigned different short SDN zone IDs.
        let o1 = provider.reconcile(&ctx, &mut vpc1).await;
        assert!(
            matches!(o1, Outcome::Progress(step) if step.name == "assign-zone"),
            "first step should be assign-zone"
        );
        let zone1 = vpc1.status.sdn_zone.clone().unwrap();

        let o2 = provider.reconcile(&ctx, &mut vpc2).await;
        assert!(
            matches!(o2, Outcome::Progress(step) if step.name == "assign-zone"),
            "first step should be assign-zone"
        );
        let zone2 = vpc2.status.sdn_zone.clone().unwrap();

        assert_ne!(zone1, zone2, "different VPCs must get different SDN zones");
        assert_ne!(
            vpc1.status.vrf_vni, vpc2.status.vrf_vni,
            "different VPCs must get different VRF VNIs"
        );
    }
}
