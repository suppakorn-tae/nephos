//! Tests: default VPC/subnet specs are written, adopted, reconciled and backfilled (#978).

use super::tests::{insert_project, test_db};
use super::*;
use crate::operations::{Registry, adapter::TypedProvider};
use crate::reconcile::{ReconcileOutcome, Reconciler};
use nephos_core::ids::ResourceId;
use nephos_core::{
    provider::{Outcome, Provider, ValidationFailure},
    resource::Resource,
};
use nephos_prov_subnet::{Spec as SubnetSpec, Status as SubnetStatus};
use nephos_prov_vpc::{VpcSpec, VpcStatus};
use serde_json::Value;

/// A provider of `$kind` with the real typed spec and status: it applies
/// nothing, so a reconcile only proves the stored row deserializes.
macro_rules! probe {
    ($name:ident, $kind:literal, $spec:ty, $status:ty) => {
        struct $name;

        #[async_trait::async_trait]
        impl Provider for $name {
            const KIND: &'static str = $kind;
            type Spec = $spec;
            type Status = $status;
            type Ctx = ();

            async fn validate(
                &self,
                _: &(),
                _: &$spec,
                _: Option<&$spec>,
            ) -> std::result::Result<(), ValidationFailure> {
                Ok(())
            }

            async fn reconcile(&self, _: &(), r: &mut Resource<$spec, $status>) -> Outcome {
                r.mark_observed();
                Outcome::Done
            }

            async fn delete(&self, _: &(), _: &mut Resource<$spec, $status>) -> Outcome {
                Outcome::Done
            }
        }
    };
}
probe!(VpcProbe, "vpc", VpcSpec, VpcStatus);
probe!(SubnetProbe, "subnet", SubnetSpec, SubnetStatus);

async fn spec_of(pool: &PgPool, id: Uuid) -> Value {
    sqlx::query_scalar("select spec from resources where id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("read spec")
}

#[tokio::test]
async fn new_project_defaults_carry_typed_specs() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let project_id = insert_project(pool, "spec-new").await;
    let (vpc_id, subnet_id) = create_default_resources(
        pool,
        &crate::queue::Queue::new(pool),
        project_id,
        OffsetDateTime::now_utc(),
    )
    .await
    .expect("create default resources");

    let vpc: VpcSpec = serde_json::from_value(spec_of(pool, vpc_id).await).expect("VpcSpec");
    assert_eq!(vpc.name, DEFAULT_VPC_NAME);
    assert_eq!(vpc.range, None);
    let subnet: SubnetSpec =
        serde_json::from_value(spec_of(pool, subnet_id).await).expect("subnet Spec");
    assert_eq!(subnet.vpc_id.as_uuid(), vpc_id);
    assert_eq!((subnet.cidr, subnet.vni, subnet.snat), (None, None, false));
}

#[tokio::test]
async fn reconcile_of_new_defaults_finds_a_valid_spec() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let project_id = insert_project(pool, "spec-reconcile").await;
    let queue = crate::queue::Queue::new(pool);
    let (vpc_id, subnet_id) =
        create_default_resources(pool, &queue, project_id, OffsetDateTime::now_utc())
            .await
            .expect("create default resources");
    let mut registry = Registry::new();
    registry.register(Box::new(TypedProvider::new(VpcProbe, ())));
    registry.register(Box::new(TypedProvider::new(SubnetProbe, ())));
    let reconciler = Reconciler::new(pool.clone(), queue, registry);

    for id in [vpc_id, subnet_id] {
        let outcome = reconciler.reconcile_resource(id).await.expect("reconcile");
        assert!(
            matches!(outcome, ReconcileOutcome::Current),
            "{id}: {outcome:?}"
        );
    }
}

#[tokio::test]
async fn adopting_a_default_with_an_empty_spec_fills_it_in_once() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let project_id = insert_project(pool, "spec-adopt").await;
    let queue = crate::queue::Queue::new(pool);
    let now = OffsetDateTime::now_utc();
    let old_vpc: Uuid = sqlx::query_scalar(
        "insert into resources (id, project_id, kind, name) values ($1, $2, 'vpc', $3) returning id",
    )
    .bind(ResourceId::new().as_uuid())
    .bind(project_id)
    .bind(DEFAULT_VPC_NAME)
    .fetch_one(pool)
    .await
    .expect("insert old default vpc");
    assert_eq!(spec_of(pool, old_vpc).await, serde_json::json!({}));

    let (vpc_id, subnet_id) = create_default_resources(pool, &queue, project_id, now)
        .await
        .expect("adopt");
    assert_eq!(vpc_id, old_vpc, "the row is adopted, not duplicated");
    let before = (spec_of(pool, vpc_id).await, spec_of(pool, subnet_id).await);
    assert!(serde_json::from_value::<VpcSpec>(before.0.clone()).is_ok());

    // A second pass is a no-op, and a spec that is already set is never replaced.
    sqlx::query(
        r#"update resources set spec = '{"name": "default-vpc", "range": "172.16.0.0/16"}' where id = $1"#,
    )
    .bind(vpc_id)
    .execute(pool)
    .await
    .expect("set a range");
    create_default_resources(pool, &queue, project_id, now)
        .await
        .expect("again");
    assert_eq!(spec_of(pool, subnet_id).await, before.1);
    assert_eq!(
        spec_of(pool, vpc_id).await["range"],
        "172.16.0.0/16",
        "an existing spec is left alone"
    );
}

/// The migration, re-run on a database that already has it (it only touches `'{}'` rows).
const MIGRATION: &str = include_str!("../../../../../migrations/0045_default_resource_specs.sql");

#[tokio::test]
async fn migration_backfills_empty_vpc_and_subnet_specs() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let project_id = insert_project(pool, "spec-backfill").await;
    let vpc = ResourceId::new().as_uuid();
    let allocated = ResourceId::new().as_uuid();
    let fresh = ResourceId::new().as_uuid();
    let orphan = ResourceId::new().as_uuid();
    for (id, kind, name, parent) in [
        (vpc, "vpc", "old-vpc", None),
        (allocated, "subnet", "old-allocated", Some(vpc)),
        (fresh, "subnet", "old-fresh", Some(vpc)),
        (orphan, "subnet", "old-orphan", None),
    ] {
        sqlx::query(
            "insert into resources (id, project_id, kind, name, parent_id) values ($1, $2, $3, $4, $5)",
        )
        .bind(id)
        .bind(project_id)
        .bind(kind)
        .bind(name)
        .bind(parent)
        .execute(pool)
        .await
        .expect("insert resource");
    }
    sqlx::query(
        "insert into vpcs (id, kind, vrf_vni, sdn_zone) values ($1, 'vpc', 1000, 'nxa1b2c3')",
    )
    .bind(vpc)
    .execute(pool)
    .await
    .expect("insert vpcs row");
    sqlx::query(
        "insert into subnets (id, kind, vpc_id, cidr, vni, vnet_id, internet_access)
         values ($1, 'subnet', $2, '10.10.40.0/24', 40, 'nxa1b2c3', true)",
    )
    .bind(allocated)
    .bind(vpc)
    .execute(pool)
    .await
    .expect("insert subnets row");
    // A resource with a spec already set stays as it is.
    let set = serde_json::json!({"name": "kept", "range": "172.16.0.0/16"});
    let kept = ResourceId::new().as_uuid();
    sqlx::query(
        "insert into resources (id, project_id, kind, name, spec) values ($1, $2, 'vpc', 'kept', $3)",
    )
    .bind(kept)
    .bind(project_id)
    .bind(&set)
    .execute(pool)
    .await
    .expect("insert vpc with a spec");

    sqlx::raw_sql(MIGRATION)
        .execute(pool)
        .await
        .expect("migrate");

    let spec: VpcSpec = serde_json::from_value(spec_of(pool, vpc).await).expect("VpcSpec");
    assert_eq!(spec.name, "old-vpc");
    let spec: SubnetSpec = serde_json::from_value(spec_of(pool, allocated).await).expect("Spec");
    assert_eq!(spec.vpc_id.as_uuid(), vpc);
    assert_eq!(spec.cidr.as_deref(), Some("10.10.40.0/24"));
    assert_eq!((spec.vni, spec.snat), (Some(40), true));
    let spec: SubnetSpec = serde_json::from_value(spec_of(pool, fresh).await).expect("Spec");
    assert_eq!(
        (spec.vpc_id.as_uuid(), spec.cidr, spec.snat),
        (vpc, None, false)
    );
    assert_eq!(
        spec_of(pool, orphan).await,
        serde_json::json!({}),
        "fails closed"
    );
    assert_eq!(
        spec_of(pool, kept).await,
        set,
        "a set spec is never touched"
    );
}
