//! Provider for kind vpc: EVPN zone + VRF per VPC, short SDN IDs, several
//! VPCs per project (NET-01, NET-03, NET-04, NET-05, NET-08, NET-14, UC-14).
//!
//! Every VPC becomes a Proxmox SDN `evpn` zone with its own VRF VXLAN ID.
//! The zone ID is a short SDN ID (`nx` + 6 hex chars) unique across the
//! cluster. The VRF VNI is unique per VPC. All steps are idempotent
//! (ARC-03): a retry finds the zone and VRF already allocated and adopts
//! them instead of creating duplicates.
//!
//! IPAM integration: the VPC's address range (`VpcSpec::range`) is validated
//! as a /16 network; the actual per-VPC /24 allocation is the subnet
//! provider's job (issue #34). The API writes the `vpcs` row (VRF VNI + SDN
//! zone) inside its create transaction (issue #188); reconcile adopts it.
//! When the row is missing (a project's default VPC, created by the engine),
//! the provider derives the zone and allocates the VNI itself.

use std::result::Result as StdResult;
use std::time::Duration;

use async_trait::async_trait;
use ipnet::Ipv4Net;
use nephos_core::error::{Error, Result};
use nephos_core::ids::ResourceId;
use nephos_core::operation::StepOutcome;
use nephos_core::provider::{Outcome, Provider, Step, UserError, ValidationFailure, WaitReason};
use nephos_core::resource::{Resource, is_valid_name};
use pve_client::{Upid, Zone, ZoneSpec};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use utoipa::ToSchema;

/// How many VRF VNI candidates to try before giving up.
const MAX_VRF_VNI_ATTEMPTS: usize = 128;

/// The EVPN controller that every zone references. It is cluster-wide and
/// pre-created; Nephos never creates or changes it.
const EVPN_CONTROLLER: &str = "evpn-controller-1";

/// Exit nodes for every VPC zone (NET-04, NET-12).
const EXIT_NODES: &[&str] = &["node-1", "node-2"];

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
    /// How many times `apply_sdn` has been called (test observability only).
    async fn apply_count(&self) -> u32 {
        let _ = self;
        0
    }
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

        // Step 4: apply the staged SDN changes (AD-05). `apply_sdn` is
        // idempotent: applying with nothing staged is harmless.
        // `ready` is the persisted terminal state: once the apply has been
        // issued we mark it, and a resume returns `Done` instead of waiting
        // again (ARC-03). Only wait while the apply has not been issued yet.
        if r.status.ready {
            return Outcome::Done;
        }
        match ctx.sdn.apply_sdn().await {
            Ok(_upid) => {
                r.status.ready = true;
                return Outcome::Wait(WaitReason::new("sdn apply"), Duration::from_secs(3));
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

/// Allocates the lowest free VRF VNI in the same window the API uses
/// (`[VRF_VNI_BASE, +4095]`, never a subnet's VNI) and creates the `vpcs`
/// row (`vrf_vni` and `sdn_zone` are NOT NULL, so the row cannot exist
/// before both are known). The `resources` row must already exist. A retry
/// reads back any VNI the row already holds (ARC-03). The `vpcs.vrf_vni`
/// unique constraint is the race backstop: a VNI claimed by another worker
/// between the pick and the insert surfaces as a unique violation and the
/// pick is repeated.
async fn allocate_vrf_vni(ctx: &VpcCtx, id: ResourceId, zone: &str) -> Result<i32> {
    let Some(pool) = &ctx.pool else {
        return Err(Error::InvalidId("no database pool configured".to_owned()));
    };
    let db_err = |e: sqlx::Error| Error::InvalidId(format!("sqlx error: {e}"));

    // Adopt a VRF VNI the row already holds (a retry or a crash-recovery).
    let current: Option<i32> = sqlx::query_scalar("select vrf_vni from vpcs where id = $1")
        .bind(id.as_uuid())
        .fetch_optional(pool)
        .await
        .map_err(db_err)?;
    if let Some(vni) = current {
        return Ok(vni);
    }

    for _ in 0..MAX_VRF_VNI_ATTEMPTS {
        let candidate: Option<i32> = sqlx::query_scalar(
            "select c from generate_series($1, $1 + 4095) as c \
             where not exists (select 1 from vpcs v where v.vrf_vni = c) \
               and not exists (select 1 from subnets s where s.vni = c) \
             order by c limit 1",
        )
        .bind(nephos_ipam::VRF_VNI_BASE)
        .fetch_optional(pool)
        .await
        .map_err(db_err)?;
        let Some(candidate) = candidate else {
            return Err(Error::InvalidId("no free VRF VNI available".to_owned()));
        };
        let inserted = sqlx::query(
            "insert into vpcs (id, kind, vrf_vni, sdn_zone) values ($1, 'vpc', $2, $3) \
             on conflict (id) do nothing",
        )
        .bind(id.as_uuid())
        .bind(candidate)
        .bind(zone)
        .execute(pool)
        .await;
        match inserted {
            Ok(rows) if rows.rows_affected() == 1 => return Ok(candidate),
            // Another worker created this row meanwhile: adopt its VNI.
            Ok(_) => {
                let held: Option<i32> =
                    sqlx::query_scalar("select vrf_vni from vpcs where id = $1")
                        .bind(id.as_uuid())
                        .fetch_optional(pool)
                        .await
                        .map_err(db_err)?;
                if let Some(vni) = held {
                    return Ok(vni);
                }
            }
            Err(e) if is_unique_violation(&e) => {
                // A taken zone will not get free by trying other VNIs.
                if e.as_database_error()
                    .and_then(|d| d.constraint())
                    .is_some_and(|c| c.contains("sdn_zone"))
                {
                    return Err(Error::InvalidId(format!(
                        "SDN zone `{zone}` is already used"
                    )));
                }
                // A racer took the picked VNI: pick again.
            }
            Err(e) => return Err(db_err(e)),
        }
    }
    Err(Error::InvalidId("no free VRF VNI available".to_owned()))
}

/// The `(sdn_zone, vrf_vni)` the `vpcs` row holds, or `None` when the row
/// does not exist yet (or no pool is configured). The row the API writes
/// before the first reconcile (issue #188) is the source of truth.
async fn stored_vpcs_row(ctx: &VpcCtx, id: ResourceId) -> Result<Option<(String, i32)>> {
    let Some(pool) = &ctx.pool else {
        return Ok(None);
    };
    sqlx::query_as("select sdn_zone, vrf_vni from vpcs where id = $1")
        .bind(id.as_uuid())
        .fetch_optional(pool)
        .await
        .map_err(|e| Error::InvalidId(format!("sqlx error: {e}")))
}

/// Whether `e` is a Postgres unique violation (23505): two workers raced and
/// one lost.
fn is_unique_violation(e: &sqlx::Error) -> bool {
    e.as_database_error()
        .is_some_and(|d| d.code().as_deref() == Some("23505"))
}

/// Returns the set of SDN zone IDs already taken by Nephos zones.
async fn zones_taken(sdn: &dyn SdnClient) -> StdResult<Vec<String>, pve_client::Error> {
    Ok(sdn.list_zones().await?.into_iter().map(|z| z.id).collect())
}

/// Generates a collision-free short SDN zone ID (`nx` + 6 hex chars).
/// [`nephos_ipam::derive_sdn_zone`] derives the candidates (from the random
/// bytes of the UUIDv7) and probes them against the supplied taken set; the
/// API's spec store uses the same derivation for the row it writes.
fn generate_sdn_zone_id(resource_id: ResourceId, taken: &[String]) -> Result<String> {
    nephos_ipam::derive_sdn_zone(resource_id.as_uuid(), taken)
        .ok_or_else(|| Error::InvalidId("no free short SDN zone ID".to_owned()))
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
mod tests {
    use super::*;
    use nephos_core::ids::{ProjectId, UserId};
    use nephos_core::kinds::Kind;
    use nephos_core::resource::Phase;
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

    /// A fresh migrated test database, or `None` when no test Postgres is
    /// reachable (the DB-backed tests skip cleanly).
    async fn setup_db() -> Option<(nephos_store::TestDatabase, PgPool)> {
        let test = match nephos_store::TestDatabase::new().await {
            Ok(t) => t,
            Err(e) => {
                eprintln!("nephos-prov-vpc: no test Postgres (set NEPHOS_TEST_ADMIN_URL): {e}");
                return None;
            }
        };
        match nephos_store::Database::connect(test.url()).await {
            Ok(db) => {
                let pool = db.pool().clone();
                Some((test, pool))
            }
            Err(e) => {
                eprintln!("nephos-prov-vpc: cannot migrate test database: {e}");
                None
            }
        }
    }

    /// A fake SDN client that records calls and returns canned answers.
    struct FakeSdn {
        zones: std::sync::Arc<std::sync::Mutex<Vec<Zone>>>,
        created: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        deleted: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        apply_count: std::sync::Arc<std::sync::Mutex<u32>>,
    }

    impl Clone for FakeSdn {
        fn clone(&self) -> Self {
            Self {
                zones: std::sync::Arc::clone(&self.zones),
                created: std::sync::Arc::clone(&self.created),
                deleted: std::sync::Arc::clone(&self.deleted),
                apply_count: std::sync::Arc::clone(&self.apply_count),
            }
        }
    }

    impl FakeSdn {
        fn new() -> Self {
            Self {
                zones: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
                created: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
                deleted: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
                apply_count: std::sync::Arc::new(std::sync::Mutex::new(0)),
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

        async fn apply_count(&self) -> u32 {
            *self.apply_count.lock().unwrap()
        }
    }

    fn make_ctx(sdn: Box<dyn SdnClient>) -> VpcCtx {
        VpcCtx { sdn, pool: None }
    }

    #[test]
    fn sdn_id_has_prefix_and_fits_eight_characters() {
        let id = nephos_ipam::derive_sdn_zone(ResourceId::new().as_uuid(), &[])
            .expect("a free ID exists");
        assert!(id.starts_with("nx"));
        assert_eq!(id.len(), 8);
        assert!(
            id[2..]
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit()),
            "{id:?} must be lowercase alphanumeric"
        );
    }

    #[test]
    fn sdn_ids_are_collision_free_under_probing() {
        // The raw 6-hex derivation has only 24 bits of entropy, so raw
        // derived IDs collide by the birthday paradox. The real guarantee
        // comes from `generate_sdn_zone_id` probing against the taken set:
        // generating IDs one at a time, each added to the taken set, never
        // returns a duplicate.
        let mut taken = Vec::new();
        for _ in 0..1_000 {
            let rid = ResourceId::new();
            let id = generate_sdn_zone_id(rid, &taken).expect("free ID exists");
            assert!(
                !taken.iter().any(|t| t == &id),
                "generate_sdn_zone_id returned a taken ID {id:?}"
            );
            taken.push(id);
        }
    }

    #[test]
    fn generate_sdn_zone_id_avoids_taken_ids() {
        let rid = ResourceId::new();
        let base = nephos_ipam::derive_sdn_zone(rid.as_uuid(), &[]).expect("a free ID exists");
        let taken = vec![base.clone()];
        let result = generate_sdn_zone_id(rid, &taken);
        assert!(result.is_ok(), "should find an alternative ID");
        let alt = result.unwrap();
        assert_ne!(alt, base, "must not return a taken ID");
        assert!(alt.starts_with("nx"));
        assert_eq!(alt.len(), 8);
    }

    #[tokio::test]
    async fn validate_accepts_valid_names_and_rejects_invalid() {
        let provider = VpcProvider;
        let ctx = make_ctx(Box::new(FakeSdn::new()));
        assert!(
            provider
                .validate(
                    &ctx,
                    &VpcSpec {
                        name: "prod-vpc".to_owned(),
                        range: None
                    },
                    None
                )
                .await
                .is_ok()
        );
        assert!(
            provider
                .validate(
                    &ctx,
                    &VpcSpec {
                        name: "a".to_owned(),
                        range: None
                    },
                    None
                )
                .await
                .is_ok()
        );
        assert!(
            provider
                .validate(
                    &ctx,
                    &VpcSpec {
                        name: "".to_owned(),
                        range: None
                    },
                    None
                )
                .await
                .is_err()
        );
        assert!(
            provider
                .validate(
                    &ctx,
                    &VpcSpec {
                        name: "Bad Name".to_owned(),
                        range: None
                    },
                    None
                )
                .await
                .is_err()
        );
        assert!(
            provider
                .validate(
                    &ctx,
                    &VpcSpec {
                        name: "-web".to_owned(),
                        range: None
                    },
                    None
                )
                .await
                .is_err()
        );
        // A valid /16 range is accepted.
        assert!(
            provider
                .validate(
                    &ctx,
                    &VpcSpec {
                        name: "prod-vpc".to_owned(),
                        range: Some("172.16.0.0/16".to_owned())
                    },
                    None
                )
                .await
                .is_ok()
        );
        // A non-/16 range is rejected.
        assert!(
            provider
                .validate(
                    &ctx,
                    &VpcSpec {
                        name: "prod-vpc".to_owned(),
                        range: Some("172.16.4.0/24".to_owned())
                    },
                    None
                )
                .await
                .is_err()
        );
        let _ = provider;
    }

    #[tokio::test]
    async fn reconcile_creates_zone_and_marks_ready() {
        // Pre-allocate the VRF VNI (DB-backed in `allocate_vrf_vni_is_unique...`);
        // here we exercise the SDN zone steps with a fake SDN client.
        let provider = VpcProvider;
        let sdn = Box::new(FakeSdn::new());
        let sdn_count = sdn.clone();
        let ctx = make_ctx(sdn);
        let mut r = resource();
        r.status.vrf_vni = Some(1000);

        // First call: assign zone
        let outcome = provider.reconcile(&ctx, &mut r).await;
        assert!(
            matches!(outcome, Outcome::Progress(step) if step.name == "assign-zone"),
            "first step should be assign-zone, got {outcome:?}"
        );
        assert!(r.status.sdn_zone.is_some(), "SDN zone should be assigned");

        // Second call: create zone
        let outcome = provider.reconcile(&ctx, &mut r).await;
        assert!(
            matches!(outcome, Outcome::Progress(step) if step.name == "create-zone"),
            "second step should be create-zone, got {outcome:?}"
        );

        // Third call: wait for apply
        let outcome = provider.reconcile(&ctx, &mut r).await;
        assert!(
            matches!(outcome, Outcome::Wait { .. }),
            "should wait for SDN apply, got {outcome:?}"
        );
        assert!(
            r.status.ready,
            "ready must be marked after issuing the apply"
        );
        let apply_once = sdn_count.apply_count().await;

        // Fourth call: resume sees `ready` already true and reaches Done
        // without re-issuing the apply (ARC-03, no endless wait).
        let outcome = provider.reconcile(&ctx, &mut r).await;
        assert_eq!(
            outcome,
            Outcome::Done,
            "resume should reach Done, got {outcome:?}"
        );
        assert_eq!(
            sdn_count.apply_count().await,
            apply_once,
            "apply must not be re-issued on resume"
        );
    }

    #[tokio::test]
    async fn reconcile_step4_ready_resume_reaches_done() {
        // A VPC whose SDN apply was already issued (ready persisted) must
        // finish immediately on resume instead of waiting again.
        let provider = VpcProvider;
        let sdn = Box::new(FakeSdn::new().with_zone("nxabc", Some(1000)));
        let sdn_count = sdn.clone();
        let ctx = make_ctx(sdn);
        let mut r = resource();
        r.status.vrf_vni = Some(1000);
        r.status.sdn_zone = Some("nxabc".to_owned());
        r.status.ready = true;

        let outcome = provider.reconcile(&ctx, &mut r).await;
        assert_eq!(
            outcome,
            Outcome::Done,
            "ready VPC should reach Done, got {outcome:?}"
        );
        assert_eq!(
            sdn_count.apply_count().await,
            0,
            "apply must not be issued when already ready"
        );
    }

    #[tokio::test]
    async fn reconcile_is_idempotent() {
        let provider = VpcProvider;
        let sdn = Box::new(FakeSdn::new());
        let ctx = make_ctx(sdn);
        let mut r = resource();
        r.status.vrf_vni = Some(1000);
        r.status.sdn_zone = Some("nxadopted".to_owned());

        // The zone exists with a matching VRF, so reconcile adopts it and
        // waits for apply.
        for _ in 0..10 {
            match provider.reconcile(&ctx, &mut r).await {
                Outcome::Done => break,
                Outcome::Wait { .. } => break,
                Outcome::Progress { .. } => {}
                other => panic!("unexpected outcome {other:?}"),
            }
        }

        let before_status = r.status.clone();
        // Running again must not change anything (ARC-03).
        let outcome = provider.reconcile(&ctx, &mut r).await;
        assert!(matches!(outcome, Outcome::Done | Outcome::Wait { .. }));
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
        let mut r = resource();
        r.status.vrf_vni = Some(1000);
        r.status.sdn_zone = Some("nxadopted".to_owned());

        // Should not create a duplicate, should verify VRF matches: the
        // existing zone is adopted and we move on to applying SDN.
        let outcome = provider.reconcile(&ctx, &mut r).await;
        assert!(
            matches!(outcome, Outcome::Wait { .. }),
            "should adopt the existing zone and wait for apply, got {outcome:?}"
        );
    }

    #[tokio::test]
    async fn existing_zone_with_wrong_vrf_is_an_error() {
        let provider = VpcProvider;
        let sdn = Box::new(FakeSdn::new().with_zone("nxwrong", Some(9999)));
        let ctx = make_ctx(sdn);
        let mut r = resource();
        r.status.vrf_vni = Some(1000);
        r.status.sdn_zone = Some("nxwrong".to_owned());

        let outcome = provider.reconcile(&ctx, &mut r).await;
        assert!(
            matches!(outcome, Outcome::Failed { .. }),
            "mismatched VRF should fail, got {outcome:?}"
        );
    }

    #[test]
    fn vrf_vni_base_is_in_valid_range() {
        assert!((1..=nephos_ipam::VNI_MAX).contains(&nephos_ipam::VRF_VNI_BASE));
    }

    #[tokio::test]
    async fn multiple_vpcs_per_project_get_unique_vrf_and_zone() {
        // DB-backed: simulates NET-14, several VPCs per project, each with
        // its own VRF and SDN zone. Skips without test Postgres.
        let Some((_test, pool)) = setup_db().await else {
            return;
        };
        let provider = VpcProvider;
        let sdn = Box::new(FakeSdn::new());
        let ctx = VpcCtx {
            sdn,
            pool: Some(pool.clone()),
        };

        // Insert the resource rows the vpcs rows hang off.
        let mut vpc1 = resource();
        vpc1.spec.name = "vpc-a".to_owned();
        let mut vpc2 = resource();
        vpc2.spec.name = "vpc-b".to_owned();

        insert_resource_row(&pool, vpc1.id, "vpc-a")
            .await
            .expect("insert vpc1");
        insert_resource_row(&pool, vpc2.id, "vpc-b")
            .await
            .expect("insert vpc2");

        // Both go through allocate-vrf and get different VRF VNIs.
        let z1 = provider.reconcile(&ctx, &mut vpc1).await;
        assert!(
            matches!(z1, Outcome::Progress(step) if step.name == "assign-zone"),
            "first step should be assign-zone"
        );
        let o1 = provider.reconcile(&ctx, &mut vpc1).await;
        assert!(
            matches!(o1, Outcome::Progress(step) if step.name == "allocate-vrf"),
            "second step should be allocate-vrf"
        );
        assert!(vpc1.status.vrf_vni.is_some());

        let z2 = provider.reconcile(&ctx, &mut vpc2).await;
        assert!(
            matches!(z2, Outcome::Progress(step) if step.name == "assign-zone"),
            "first step should be assign-zone"
        );
        let o2 = provider.reconcile(&ctx, &mut vpc2).await;
        assert!(
            matches!(o2, Outcome::Progress(step) if step.name == "allocate-vrf"),
            "second step should be allocate-vrf"
        );
        assert!(vpc2.status.vrf_vni.is_some());
        assert_ne!(
            vpc1.status.vrf_vni, vpc2.status.vrf_vni,
            "different VPCs must get different VRF VNIs"
        );
    }

    /// Inserts the `resources` row (and its project) a `vpcs` row hangs off.
    async fn insert_resource_row(pool: &PgPool, id: ResourceId, name: &str) -> Result<()> {
        let db_err = |e: sqlx::Error| Error::InvalidId(format!("sqlx error: {e}"));
        let project: uuid::Uuid =
            sqlx::query_scalar("insert into projects (name) values ($1) returning id")
                .bind(format!("p-{name}"))
                .fetch_one(pool)
                .await
                .map_err(db_err)?;
        sqlx::query(
            "insert into resources (id, project_id, kind, name) values ($1, $2, 'vpc', $3)",
        )
        .bind(id.as_uuid())
        .bind(project)
        .bind(name)
        .execute(pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    #[tokio::test]
    async fn allocate_vrf_vni_is_unique_and_idempotent() {
        let Some((_test, pool)) = setup_db().await else {
            return;
        };
        let ctx = VpcCtx {
            sdn: Box::new(FakeSdn::new()),
            pool: Some(pool.clone()),
        };
        let id1 = ResourceId::new();
        let id2 = ResourceId::new();
        insert_resource_row(&pool, id1, "vpc-a")
            .await
            .expect("insert vpc1");
        insert_resource_row(&pool, id2, "vpc-b")
            .await
            .expect("insert vpc2");

        let vni1 = allocate_vrf_vni(&ctx, id1, "nxaaaaaa").await.expect("vni1");
        let vni2 = allocate_vrf_vni(&ctx, id2, "nxbbbbbb").await.expect("vni2");
        assert_ne!(vni1, vni2, "different VPCs get different VRF VNIs");

        // A retry returns the same VNI (read back from the row).
        let again1 = allocate_vrf_vni(&ctx, id1, "nxaaaaaa")
            .await
            .expect("vni1 again");
        assert_eq!(again1, vni1, "retry returns the held VNI (ARC-03)");
    }

    #[tokio::test]
    async fn reconcile_adopts_the_row_the_api_wrote() {
        // DB-backed (issue #188, option A): the API's spec store writes the
        // `vpcs` row before the first reconcile. Reconcile adopts the stored
        // VNI and zone — it must not re-derive the zone, or the row and
        // Proxmox would disagree.
        let Some((_test, pool)) = setup_db().await else {
            return;
        };
        let provider = VpcProvider;
        let sdn = Box::new(FakeSdn::new());
        let ctx = VpcCtx {
            sdn,
            pool: Some(pool.clone()),
        };
        let mut r = resource();
        insert_resource_row(&pool, r.id, "adopted-vpc")
            .await
            .expect("insert resource");
        sqlx::query(
            "insert into vpcs (id, kind, vrf_vni, sdn_zone) values ($1, 'vpc', 1234, 'nxapi188')",
        )
        .bind(r.id.as_uuid())
        .execute(&pool)
        .await
        .expect("insert vpcs row");

        // Step 0 adopts both values from the row.
        let outcome = provider.reconcile(&ctx, &mut r).await;
        assert!(
            matches!(outcome, Outcome::Progress(step) if step.name == "adopt-allocation"),
            "should adopt the stored allocation, got {outcome:?}"
        );
        assert_eq!(r.status.sdn_zone.as_deref(), Some("nxapi188"));
        assert_eq!(r.status.vrf_vni, Some(1234));

        // The zone is created with the adopted id and VRF; the VNI is not
        // re-allocated.
        let outcome = provider.reconcile(&ctx, &mut r).await;
        assert!(
            matches!(outcome, Outcome::Progress(step) if step.name == "create-zone"),
            "should create the zone next, got {outcome:?}"
        );
        let (vni,): (i32,) = sqlx::query_as("select vrf_vni from vpcs where id = $1")
            .bind(r.id.as_uuid())
            .fetch_one(&pool)
            .await
            .expect("vpcs row");
        assert_eq!(vni, 1234, "the stored VNI must be kept");
    }

    #[tokio::test]
    async fn parse_vpc_range_accepts_slash16_and_rejects_others() {
        assert!(parse_vpc_range("172.16.0.0/16").is_ok());
        assert!(parse_vpc_range("10.0.0.0/16").is_ok());
        assert!(parse_vpc_range("172.16.4.0/24").is_err()); // not /16
        assert!(parse_vpc_range("172.16.1.0/16").is_err()); // host bits set
        assert!(parse_vpc_range("not-a-cidr").is_err());
    }
}
