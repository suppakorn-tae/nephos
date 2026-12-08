//! Tests for the VPC provider.

use super::*;
use async_trait::async_trait;
use nephos_core::ids::{ProjectId, ResourceId, UserId};
use nephos_core::kinds::Kind;
use nephos_core::resource::Phase;
use pve_client::{Upid, Zone};
use std::result::Result as StdResult;
use time::OffsetDateTime;

pub(super) fn at(s: &str) -> OffsetDateTime {
    let format =
        time::macros::format_description!("[year]-[month]-[day]T[hour]:[minute]:[second]Z");
    let defaults = time::parsing::Parsed::new()
        .with_offset_hour(0)
        .expect("0 is a valid offset hour")
        .with_offset_minute_signed(0)
        .expect("0 is a valid offset minute");
    OffsetDateTime::parse_with_defaults(s.as_bytes(), &format, defaults).expect("time")
}

pub(super) fn spec() -> VpcSpec {
    VpcSpec {
        name: "prod-vpc".to_owned(),
        range: None,
    }
}

pub(super) fn resource() -> Resource<VpcSpec, VpcStatus> {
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
pub(super) async fn setup_db() -> Option<(nephos_store::TestDatabase, PgPool)> {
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
pub(super) struct FakeSdn {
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

pub(super) fn make_ctx(sdn: Box<dyn SdnClient>) -> VpcCtx {
    VpcCtx { sdn, pool: None }
}

#[test]
fn sdn_id_has_prefix_and_fits_eight_characters() {
    let id =
        nephos_ipam::derive_sdn_zone(ResourceId::new().as_uuid(), &[]).expect("a free ID exists");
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

#[test]
fn vrf_vni_base_is_in_valid_range() {
    assert!((1..=nephos_ipam::VNI_MAX).contains(&nephos_ipam::VRF_VNI_BASE));
}

/// Inserts the `resources` row (and its project) a `vpcs` row hangs off.
pub(super) async fn insert_resource_row(pool: &PgPool, id: ResourceId, name: &str) -> Result<()> {
    let db_err = |e: sqlx::Error| Error::InvalidId(format!("sqlx error: {e}"));
    let project: uuid::Uuid =
        sqlx::query_scalar("insert into projects (name) values ($1) returning id")
            .bind(format!("p-{name}"))
            .fetch_one(pool)
            .await
            .map_err(db_err)?;
    sqlx::query("insert into resources (id, project_id, kind, name) values ($1, $2, 'vpc', $3)")
        .bind(id.as_uuid())
        .bind(project)
        .bind(name)
        .execute(pool)
        .await
        .map_err(db_err)?;
    Ok(())
}

#[tokio::test]
async fn parse_vpc_range_accepts_slash16_and_rejects_others() {
    assert!(parse_vpc_range("172.16.0.0/16").is_ok());
    assert!(parse_vpc_range("10.0.0.0/16").is_ok());
    assert!(parse_vpc_range("172.16.4.0/24").is_err()); // not /16
    assert!(parse_vpc_range("172.16.1.0/16").is_err()); // host bits set
    assert!(parse_vpc_range("not-a-cidr").is_err());
}

mod alloc;
mod reconcile;
