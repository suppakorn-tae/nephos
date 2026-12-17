//! A VPC or subnet created through the API stores its kind spec in
//! `resources.spec`, so the reconciler can load it (issue #990).

use axum::http::StatusCode;
use nephos_core::{
    provider::{Outcome, Provider, ValidationFailure},
    resource::Resource,
};
use nephos_engine::operations::{Registry, adapter::TypedProvider};
use nephos_engine::queue::Queue;
use nephos_engine::reconcile::{ReconcileOutcome, Reconciler};
use nephos_prov_subnet::{Spec as SubnetSpec, Status as SubnetStatus};
use nephos_prov_vpc::{VpcSpec, VpcStatus};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::{TestServer, patch_json, post_json, project, signed_in, uuid_of};

/// A provider of `$kind` with the real typed spec and status that applies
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
            ) -> Result<(), ValidationFailure> {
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

/// Creates a VPC and a subnet through the API; returns their ids.
async fn create_pair(server: &TestServer, token: &str, p: Uuid, subnet: Value) -> (Uuid, Uuid) {
    let r = post_json(
        server,
        &format!("/api/projects/{p}/vpc"),
        json!({"name": "net", "spec": {}}),
        Some(token),
    )
    .await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
    let vpc = uuid_of(&r.json(), "resource_id");
    let r = post_json(
        server,
        &format!("/api/projects/{p}/subnet"),
        json!({"name": "sub", "parent_id": vpc, "spec": subnet}),
        Some(token),
    )
    .await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
    (vpc, uuid_of(&r.json(), "resource_id"))
}

#[tokio::test]
async fn api_created_vpc_and_subnet_store_a_typed_spec() {
    let Some(server) = TestServer::start_net().await else {
        return;
    };
    let (_u, token) = signed_in(&server, "tae", false).await;
    let p = project(&server, &token).await;
    let (vpc, subnet) = create_pair(&server, &token, p, json!({})).await;
    let pool = server.pool();

    let spec: VpcSpec = serde_json::from_value(spec_of(pool, vpc).await).expect("VpcSpec");
    assert_eq!((spec.name.as_str(), spec.range), ("net", None));

    let spec: SubnetSpec = serde_json::from_value(spec_of(pool, subnet).await).expect("Spec");
    let (cidr, vni): (String, i32) =
        sqlx::query_as("select cidr::text, vni from subnets where id = $1")
            .bind(subnet)
            .fetch_one(pool)
            .await
            .expect("subnets row");
    assert_eq!(spec.vpc_id.as_uuid(), vpc);
    assert_eq!(spec.cidr.as_deref(), Some(cidr.as_str()));
    assert_eq!((spec.vni, spec.snat), (Some(vni), true));

    // A chosen cidr and vni, and snat off, are stored as given.
    let r = post_json(
        &server,
        &format!("/api/projects/{p}/subnet"),
        json!({"name": "chosen", "parent_id": vpc,
               "spec": {"cidr": "172.16.10.0/24", "vni": 777, "snat": false}}),
        Some(&token),
    )
    .await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
    let chosen = uuid_of(&r.json(), "resource_id");
    let spec: SubnetSpec = serde_json::from_value(spec_of(pool, chosen).await).expect("Spec");
    assert_eq!(spec.cidr.as_deref(), Some("172.16.10.0/24"));
    assert_eq!((spec.vni, spec.snat), (Some(777), false));
}

#[tokio::test]
async fn reconcile_of_api_created_vpc_and_subnet_finds_a_valid_spec() {
    let Some(server) = TestServer::start_net().await else {
        return;
    };
    let (_u, token) = signed_in(&server, "tae", false).await;
    let p = project(&server, &token).await;
    let (vpc, subnet) = create_pair(&server, &token, p, json!({})).await;
    let mut registry = Registry::new();
    registry.register(Box::new(TypedProvider::new(VpcProbe, ())));
    registry.register(Box::new(TypedProvider::new(SubnetProbe, ())));
    let pool = server.pool();
    let reconciler = Reconciler::new(pool.clone(), Queue::new(pool), registry);

    for id in [vpc, subnet] {
        let outcome = reconciler.reconcile_resource(id).await.expect("reconcile");
        assert!(
            matches!(outcome, ReconcileOutcome::Current),
            "{id}: {outcome:?}"
        );
    }
}

#[tokio::test]
async fn snat_patch_keeps_resource_spec_in_step_with_the_subnet_row() {
    let Some(server) = TestServer::start_net().await else {
        return;
    };
    let (_u, token) = signed_in(&server, "tae", false).await;
    let p = project(&server, &token).await;
    let (_vpc, subnet) = create_pair(&server, &token, p, json!({})).await;
    let pool = server.pool();
    let before = spec_of(pool, subnet).await;

    for snat in [false, true] {
        let r = patch_json(
            &server,
            &format!("/api/projects/{p}/subnet/{subnet}"),
            json!({"spec": {"snat": snat}}),
            Some(&token),
        )
        .await;
        assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
        let row: bool = sqlx::query_scalar("select internet_access from subnets where id = $1")
            .bind(subnet)
            .fetch_one(pool)
            .await
            .expect("row");
        let spec: SubnetSpec = serde_json::from_value(spec_of(pool, subnet).await).expect("Spec");
        assert_eq!((row, spec.snat), (snat, snat));
    }
    assert_eq!(spec_of(pool, subnet).await, before, "back to the start");
}
