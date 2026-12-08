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

use async_trait::async_trait;
use ipnet::Ipv4Net;
use nephos_core::condition::{Condition, ConditionStatus, ConditionType};
use nephos_core::ids::ResourceId;
use nephos_core::operation::StepOutcome;
use nephos_core::provider::{Outcome, Provider, Step, UserError, ValidationFailure};
use nephos_core::resource::{Phase, Resource};
use nephos_core::utoipa::ToSchema;
use pve_client::PveClient;
use sdn::Sdn;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use time::OffsetDateTime;

pub use sdn::{FakeSdn, PveSdn};

/// The default VPC range subnets are allocated from (NET-02).
pub const DEFAULT_VPC_RANGE: &str = "172.16.0.0/16";
/// First octets of the third byte reserved and never allocated (NET-09).
const RESERVED_OCTETS: u8 = 4;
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
        _ctx: &Self::Ctx,
        new: &Self::Spec,
        _old: Option<&Self::Spec>,
    ) -> std::result::Result<(), ValidationFailure> {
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

        let cidr = match r.status.cidr.as_deref().unwrap().parse::<Ipv4Net>() {
            Ok(n) => n,
            Err(_) => {
                return Outcome::Failed(UserError::new("stale subnet allocation".to_owned(), None));
            }
        };
        let vni = r.status.vni.expect("allocated with a cidr");
        let vnet_id = r.status.vnet_id.as_deref().expect("allocated with a cidr");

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
                Err(e) => return Outcome::Failed(UserError::new(e.to_string(), None)),
            };
            r.status.vnet_created = true;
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

        // Step 3: create the SDN subnet with its gateway.
        if !r.status.subnet_created {
            let gateway = gateway_of(&cidr);
            let created = match ctx
                .sdn
                .ensure_subnet(vnet_id, &cidr.to_string(), gateway, r.spec.snat)
                .await
            {
                Ok(c) => c,
                Err(e) => return Outcome::Failed(UserError::new(e.to_string(), None)),
            };
            r.status.subnet_created = true;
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

        // Step 4: apply the staged SDN changes and finalize.
        if let Err(e) = ctx.sdn.apply().await {
            return Outcome::Failed(UserError::new(e.to_string(), None));
        }
        r.status.snat = r.spec.snat;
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
    async fn delete(&self, ctx: &Self::Ctx, r: &mut Resource<Self::Spec, Self::Status>) -> Outcome {
        let Some(vnet_id) = r.status.vnet_id.as_deref() else {
            return Outcome::Done;
        };

        if r.status.subnet_created
            && let Some(cidr) = r.status.cidr.as_deref()
        {
            match ctx.sdn.delete_subnet(vnet_id, cidr).await {
                Ok(false) => {} // already gone
                Ok(true) => {
                    return Outcome::Progress(Step {
                        seq: 0,
                        name: "delete-subnet",
                        outcome: StepOutcome::Ok,
                    });
                }
                Err(e) => return Outcome::Failed(UserError::new(e.to_string(), None)),
            }
        }

        if r.status.vnet_created {
            match ctx.sdn.delete_vnet(vnet_id).await {
                Ok(false) => {}
                Ok(true) => {
                    return Outcome::Progress(Step {
                        seq: 1,
                        name: "delete-vnet",
                        outcome: StepOutcome::Ok,
                    });
                }
                Err(e) => return Outcome::Failed(UserError::new(e.to_string(), None)),
            }
        }

        r.status = Status::default();
        r.phase = Phase::Deleting;
        Outcome::Done
    }
}

impl SubnetProvider {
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
    async fn allocate(
        &self,
        ctx: &Ctx,
        r: &mut Resource<Spec, Status>,
        now: OffsetDateTime,
    ) -> Outcome {
        let vnet_id = vnet_id_of(r.id);
        let (cidr, vni) = match &r.spec.cidr {
            Some(want) => {
                let net: Ipv4Net = match want.parse() {
                    Ok(n) => n,
                    Err(_) => {
                        return Outcome::Failed(UserError::new(
                            format!("`{want}` is not a valid CIDR"),
                            None,
                        ));
                    }
                };
                let n = net;
                if n.prefix_len() != 24 || n.network() != n.addr() {
                    return Outcome::Failed(UserError::new(
                        format!("`{want}` is not a /24 network"),
                        Some("pick a whole-octet /24 inside the VPC range".into()),
                    ));
                }
                if !in_range(ctx.range, &n) {
                    return Outcome::Failed(UserError::new(
                        format!("`{want}` is outside the VPC range {}", ctx.range),
                        Some("pick a /24 from the address map".into()),
                    ));
                }
                let vni = r.spec.vni.unwrap_or(third_octet(&n) as i32);
                (n, vni)
            }
            None => match self.next_free(ctx).await {
                Some((n, vni)) => (n, vni),
                None => {
                    return Outcome::Failed(UserError::new(
                        "no free /24 left in the VPC range".to_owned(),
                        Some("free an unused subnet or enlarge the VPC range".into()),
                    ));
                }
            },
        };

        let new = nephos_ipam::NewSubnet {
            id: r.id.as_uuid(),
            vpc_id: r.spec.vpc_id.as_uuid(),
            vni,
            vnet_id: &vnet_id,
        };
        let allocated = match nephos_ipam::allocate_subnet_at(&ctx.pool, ctx.range, &new, cidr)
            .await
        {
            Ok(c) => c,
            Err(nephos_ipam::Error::SubnetTaken(_)) => {
                return Outcome::Failed(UserError::new(
                    format!("`{cidr}` is already allocated"),
                    Some("pick another free /24 from the address map".into()),
                ));
            }
            Err(nephos_ipam::Error::VniTaken(vni)) => {
                return Outcome::Failed(UserError::new(
                    format!("VNI {vni} is already in use"),
                    Some("pick another VNI".into()),
                ));
            }
            Err(nephos_ipam::Error::VnetIdTaken(vnet_id)) => {
                return Outcome::Failed(UserError::new(
                    format!("vnet {vnet_id} is already in use"),
                    None,
                ));
            }
            Err(e) => {
                return Outcome::Failed(UserError::new(format!("allocation failed: {e}"), None));
            }
        };
        debug_assert_eq!(allocated, cidr, "IPAM returned the requested /24");

        r.status.cidr = Some(cidr.to_string());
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

    /// Find the lowest free /24 in `ctx.range` at or above the reserved
    /// octets, plus its derived VNI (third octet). `None` when exhausted.
    async fn next_free(&self, ctx: &Ctx) -> Option<(Ipv4Net, i32)> {
        let base = ctx.range.addr();
        let [a, b, _, _] = base.octets();
        let used: Vec<String> = sqlx::query_scalar("select cidr::text from subnets")
            .fetch_all(&ctx.pool)
            .await
            .ok()?;
        let mut used_octets = std::collections::BTreeSet::new();
        for cidr in &used {
            if let Ok(n) = cidr.parse::<Ipv4Net>()
                && n.prefix_len() == 24
            {
                let [_, _, o, _] = n.addr().octets();
                used_octets.insert(o);
            }
        }
        for octet in RESERVED_OCTETS..=255u8 {
            if used_octets.contains(&octet) {
                continue;
            }
            let ip = Ipv4Addr::new(a, b, octet, 0);
            let net = Ipv4Net::new_assert(ip, 24);
            if !in_range(ctx.range, &net) {
                continue;
            }
            return Some((net, third_octet(&net) as i32));
        }
        None
    }
}

/// The VNet id derived from the resource uuid: `nx` plus six hex characters
/// (SDN ids are at most 8 characters, NET-08). The characters come from the
/// random tail of the UUIDv7: its head is a millisecond timestamp, so ids
/// created close together would share it and collide.
fn vnet_id_of(id: ResourceId) -> String {
    let hex = id.as_uuid().simple().to_string();
    format!("nx{}", &hex[hex.len() - 6..])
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
        let id = vnet_id_of(ResourceId::new());
        assert!(id.starts_with("nx"));
        assert!(id.len() <= 8);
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
                .any(|(v, c)| v == &vnet_id && c == &cidr)
        );

        // Second run: already at spec, nothing happens again (ARC-03).
        let before = r.clone();
        assert_eq!(provider.reconcile(&ctx, &mut r).await, Outcome::Done);
        assert_eq!(provider.reconcile(&ctx, &mut r).await, Outcome::Done);
        assert_eq!(r, before);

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
}
