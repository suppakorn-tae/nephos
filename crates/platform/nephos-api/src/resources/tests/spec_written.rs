//! A VPC, subnet, Virtual Machine or volume created through the API stores its
//! kind spec in `resources.spec`, so the reconciler can load it (issues #990, #1027).

use std::sync::Arc;

use axum::http::StatusCode;
use nephos_core::{
    provider::{Outcome, Provider, ValidationFailure},
    resource::Resource,
};
use nephos_engine::operations::{Registry, adapter::TypedProvider};
use nephos_engine::queue::Queue;
use nephos_engine::reconcile::{ReconcileOutcome, Reconciler};
use nephos_prov_subnet::{Spec as SubnetSpec, Status as SubnetStatus};
use nephos_prov_vm::{DesiredPower, VmPowerState, VmSpec, VmStatus};
use nephos_prov_volume::{VolumeSpec, VolumeStatus};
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
probe!(VmProbe, "vm", VmSpec, VmStatus);
probe!(VolumeProbe, "volume", VolumeSpec, VolumeStatus);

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

/// A finished image build and a storage class for a VM to point at.
async fn seed_image_and_class(pool: &PgPool) -> (Uuid, Uuid) {
    let release: Uuid = sqlx::query_scalar(
        "insert into image_releases (distro, release, display_name, offered) \
         values ('debian', '12', 'Debian 12', true) returning id",
    )
    .fetch_one(pool)
    .await
    .expect("release");
    let build = sqlx::query_scalar(
        "insert into image_builds (release_id, serial, reason, test_result) \
         values ($1, '1', 'manual', 'full') returning id",
    )
    .bind(release)
    .fetch_one(pool)
    .await
    .expect("build");
    let class =
        sqlx::query_scalar("insert into storage_classes (name) values ('flex') returning id")
            .fetch_one(pool)
            .await
            .expect("class");
    (build, class)
}

async fn create_vm(server: &TestServer, token: &str, p: Uuid, subnet: Uuid) -> Uuid {
    let (build, class) = seed_image_and_class(server.pool()).await;
    let r = post_json(
        server,
        &format!("/api/projects/{p}/vm"),
        json!({"name": "web", "spec": {
            "image_build_id": build, "subnet_id": subnet, "vcpu": 2, "memory_mib": 2048,
            "boot_disk_gib": 20, "boot_storage_class_id": class, "login_user": "debian",
        }}),
        Some(token),
    )
    .await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
    uuid_of(&r.json(), "resource_id")
}

async fn status_of(pool: &PgPool, id: Uuid) -> Value {
    sqlx::query_scalar("select status from resources where id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("read status")
}

#[tokio::test]
async fn api_created_vm_stores_a_typed_spec_and_status() {
    let Some(server) = TestServer::start_net().await else {
        return;
    };
    let (_u, token) = signed_in(&server, "tae", false).await;
    let p = project(&server, &token).await;
    let (_vpc, subnet) = create_pair(&server, &token, p, json!({})).await;
    let vm = create_vm(&server, &token, p, subnet).await;
    let pool = server.pool();

    let spec: VmSpec = serde_json::from_value(spec_of(pool, vm).await).expect("VmSpec");
    assert_eq!(spec.project_id.as_uuid(), p);
    assert_eq!((spec.subnet_id, spec.vcpu), (subnet, 2));
    assert_eq!((spec.memory_mib, spec.boot_disk_gib), (2048, 20));
    assert_eq!(spec.desired_power, DesiredPower::Running);
    let status: VmStatus = serde_json::from_value(status_of(pool, vm).await).expect("VmStatus");
    let vmid: i32 = sqlx::query_scalar("select vmid from virtual_machines where id = $1")
        .bind(vm)
        .fetch_one(pool)
        .await
        .expect("vmid");
    assert_eq!(i64::from(status.vmid), i64::from(vmid));
    assert_eq!(status.power_state, VmPowerState::Provisioning);
}

#[tokio::test]
async fn reconcile_of_api_created_vm_finds_a_valid_spec_and_edits_keep_it_in_step() {
    let Some(server) = TestServer::start_net().await else {
        return;
    };
    let (_u, token) = signed_in(&server, "tae", false).await;
    let p = project(&server, &token).await;
    let (_vpc, subnet) = create_pair(&server, &token, p, json!({})).await;
    let vm = create_vm(&server, &token, p, subnet).await;
    let mut registry = Registry::new();
    registry.register(Box::new(TypedProvider::new(VmProbe, ())));
    let pool = server.pool();
    let reconciler = Reconciler::new(pool.clone(), Queue::new(pool), registry);
    let outcome = reconciler.reconcile_resource(vm).await.expect("reconcile");
    assert!(matches!(outcome, ReconcileOutcome::Current), "{outcome:?}");

    // A resize and a power change rewrite the spec; the reconciler's status stays.
    let status_before = status_of(pool, vm).await;
    let r = patch_json(
        &server,
        &format!("/api/projects/{p}/vm/{vm}"),
        json!({"spec": {"vcpu": 4, "desired_power": "stopped"}}),
        Some(&token),
    )
    .await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
    let spec: VmSpec = serde_json::from_value(spec_of(pool, vm).await).expect("VmSpec");
    assert_eq!((spec.vcpu, spec.desired_power), (4, DesiredPower::Stopped));
    assert_eq!(status_of(pool, vm).await, status_before);
    let outcome = reconciler.reconcile_resource(vm).await.expect("reconcile");
    assert!(matches!(outcome, ReconcileOutcome::Current), "{outcome:?}");
}

#[tokio::test]
async fn a_vm_whose_status_is_still_empty_gets_it_filled_by_an_edit() {
    let Some(server) = TestServer::start_net().await else {
        return;
    };
    let (_u, token) = signed_in(&server, "tae", false).await;
    let p = project(&server, &token).await;
    let (_vpc, subnet) = create_pair(&server, &token, p, json!({})).await;
    let vm = create_vm(&server, &token, p, subnet).await;
    let pool = server.pool();
    // A VM created before the fix has neither column set.
    sqlx::query("update resources set spec = '{}', status = '{}' where id = $1")
        .bind(vm)
        .execute(pool)
        .await
        .expect("reset");
    let r = patch_json(
        &server,
        &format!("/api/projects/{p}/vm/{vm}"),
        json!({"spec": {"desired_power": "stopped"}}),
        Some(&token),
    )
    .await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
    serde_json::from_value::<VmSpec>(spec_of(pool, vm).await).expect("VmSpec");
    serde_json::from_value::<VmStatus>(status_of(pool, vm).await).expect("VmStatus");
}

#[tokio::test]
async fn api_created_volume_stores_a_typed_spec() {
    let Some(server) = TestServer::start_with_specs(|_| {
        super::KindSpecs::new().with(Arc::new(super::VolumeSpecStore))
    })
    .await
    else {
        return;
    };
    let class = super::seed_volume_storage(server.pool()).await;
    let (_u, token) = signed_in(&server, "tae", false).await;
    let p = project(&server, &token).await;
    let r = post_json(
        &server,
        &format!("/api/projects/{p}/volume"),
        json!({"name": "data", "spec": {"size_gib": 5}}),
        Some(&token),
    )
    .await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
    let volume = uuid_of(&r.json(), "resource_id");
    let pool = server.pool();
    let spec: VolumeSpec = serde_json::from_value(spec_of(pool, volume).await).expect("VolumeSpec");
    assert_eq!((spec.size_gib, spec.storage_class_id), (5, Some(class)));

    let r = patch_json(
        &server,
        &format!("/api/projects/{p}/volume/{volume}"),
        json!({"spec": {"size_gib": 8}}),
        Some(&token),
    )
    .await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
    let spec: VolumeSpec = serde_json::from_value(spec_of(pool, volume).await).expect("VolumeSpec");
    assert_eq!(spec.size_gib, 8);

    let mut registry = Registry::new();
    registry.register(Box::new(TypedProvider::new(VolumeProbe, ())));
    let reconciler = Reconciler::new(pool.clone(), Queue::new(pool), registry);
    let outcome = reconciler
        .reconcile_resource(volume)
        .await
        .expect("reconcile");
    assert!(matches!(outcome, ReconcileOutcome::Current), "{outcome:?}");
}
