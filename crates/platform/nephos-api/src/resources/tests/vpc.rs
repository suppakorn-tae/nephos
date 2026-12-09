//! End-to-end tests of the `vpc` and `subnet` spec stores, part 1: creating
//! and updating (issue #188). Shares the harness of `tests.rs`.

use std::sync::Arc;

use axum::http::StatusCode;
use nephos_store::{Database, TestDatabase};
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

use super::{
    TestResponse, TestServer, get_json, patch_json, post_json, project, signed_in, uuid_of,
};
use crate::AppState;
use crate::resources::{KindSpecs, SubnetSpecStore, VmSpecStore, VpcSpecStore};

impl TestServer {
    /// A server with the real `vm`, `vpc` and `subnet` spec stores (#188),
    /// wired like `main.rs` does.
    pub(super) async fn start_net() -> Option<Self> {
        let database = TestDatabase::new().await.ok()?;
        let db = Database::connect(database.url()).await.ok()?;
        let pool = db.pool().clone();
        let specs = KindSpecs::new()
            .with(Arc::new(VmSpecStore::new(pool.clone())))
            .with(Arc::new(VpcSpecStore::new(pool.clone())))
            .with(Arc::new(SubnetSpecStore::new(pool)));
        let state = AppState::new(db).with_kind_specs(specs);
        let app = crate::router(state.clone());
        Some(Self {
            app,
            state,
            _database: database,
        })
    }
}

/// A `resources` row without a subtype row (FK to the project holds; the
/// subtype tables have no FK checks that matter here).
pub(super) async fn bare_resource(pool: &PgPool, project: Uuid, kind: &str, name: &str) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query("insert into resources (id, project_id, kind, name) values ($1, $2, $3, $4)")
        .bind(id)
        .bind(project)
        .bind(kind)
        .bind(name)
        .execute(pool)
        .await
        .expect("insert resource");
    id
}

async fn quota_project(
    max_vpcs: Option<i32>,
    max_subnets_per_vpc: Option<i32>,
) -> Option<(TestServer, String, Uuid)> {
    let server = TestServer::start_net().await?;
    let (_u, token) = signed_in(&server, "tae", false).await;
    let p = project(&server, &token).await;
    if max_vpcs.is_some() || max_subnets_per_vpc.is_some() {
        sqlx::query(
            "insert into project_quotas (project_id, max_vpcs, max_subnets_per_vpc) \
             values ($1, $2, $3)",
        )
        .bind(p)
        .bind(max_vpcs)
        .bind(max_subnets_per_vpc)
        .execute(server.pool())
        .await
        .expect("set network quotas");
    }
    Some((server, token, p))
}

async fn create_vpc(server: &TestServer, token: &str, p: Uuid, name: &str) -> TestResponse {
    post_json(
        server,
        &format!("/api/projects/{p}/vpc"),
        json!({"name": name, "spec": {}}),
        Some(token),
    )
    .await
}

fn assert_one_create_fits(a: TestResponse, b: TestResponse) -> TestResponse {
    let mut responses = [a, b];
    responses.sort_unstable_by_key(|r| r.status);
    let [accepted, refused] = responses;
    assert_eq!(
        [accepted.status, refused.status],
        [StatusCode::ACCEPTED, StatusCode::UNPROCESSABLE_ENTITY],
        "{}\n{}",
        accepted.text,
        refused.text
    );
    refused
}

#[tokio::test]
async fn vpc_create_is_refused_at_max_vpcs() {
    let Some((server, token, p)) = quota_project(Some(1), None).await else {
        return;
    };
    // Project creation already made a default VPC, still pending provisioning.
    let r = create_vpc(&server, &token, p, "extra-vpc").await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.text);
    assert_eq!(
        r.json()["error"],
        "the project's VPC quota would be exceeded; delete a VPC or ask an admin to raise the quota"
    );
}

#[tokio::test]
async fn vpc_create_without_quota_row_is_unlimited() {
    let Some((server, token, p)) = quota_project(None, None).await else {
        return;
    };
    let r = create_vpc(&server, &token, p, "extra-vpc").await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
}

#[tokio::test]
async fn subnet_create_is_refused_at_max_subnets_per_vpc() {
    let Some((server, token, p)) = quota_project(None, Some(1)).await else {
        return;
    };
    let r = create_vpc(&server, &token, p, "net").await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
    let vpc_id = uuid_of(&r.json(), "resource_id");
    // The default subnet belongs to another VPC, so one create fits here.
    let base = format!("/api/projects/{p}/subnet");
    let create = |name: &str| {
        post_json(
            &server,
            &base,
            json!({"name": name, "parent_id": vpc_id, "spec": {}}),
            Some(&token),
        )
    };
    let (a, b) = tokio::join!(create("sub-a"), create("sub-b"));
    assert_eq!(
        assert_one_create_fits(a, b).json()["error"],
        "the VPC's subnet quota would be exceeded; delete a subnet or ask an admin to raise the quota"
    );
}

#[tokio::test]
async fn deleting_vpcs_do_not_count() {
    let Some((server, token, p)) = quota_project(Some(1), None).await else {
        return;
    };
    let deleting = sqlx::query(
        "update resources set deleting_at = now() where project_id = $1 and kind = 'vpc'",
    )
    .bind(p)
    .execute(server.pool())
    .await
    .expect("mark the default VPC for deletion");
    assert_eq!(deleting.rows_affected(), 1);

    // The deleting VPC leaves room for exactly one replacement.
    let (a, b) = tokio::join!(
        create_vpc(&server, &token, p, "replacement-a"),
        create_vpc(&server, &token, p, "replacement-b"),
    );
    assert_one_create_fits(a, b);
}

#[tokio::test]
async fn real_net_store_creates_vpc_and_subnets() {
    let Some(server) = TestServer::start_net().await else {
        return;
    };
    let (_u, token) = signed_in(&server, "tae", false).await;
    let p = project(&server, &token).await;
    let vpc_base = format!("/api/projects/{p}/vpc");
    let sub_base = format!("/api/projects/{p}/subnet");

    // The kinds list marks vpc and subnet writable now that they have stores.
    let r = get_json(&server, "/api/kinds", Some(&token)).await;
    let kinds_json = r.json();
    let kinds = kinds_json.as_array().expect("array");
    assert_eq!(
        kinds
            .iter()
            .find(|k| k["kind"] == "vpc")
            .expect("vpc")
            .get("writable"),
        Some(&json!(true))
    );
    assert_eq!(
        kinds
            .iter()
            .find(|k| k["kind"] == "subnet")
            .expect("subnet")
            .get("writable"),
        Some(&json!(true))
    );

    // A VPC has no spec fields; the empty spec allocates the VRF VNI and the
    // SDN zone into the vpcs row inside the create transaction (#188, A).
    let r = post_json(
        &server,
        &vpc_base,
        json!({"name": "net", "spec": {}}),
        Some(&token),
    )
    .await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
    let vpc_id = uuid_of(&r.json(), "resource_id");
    let (vni, zone): (i32, String) =
        sqlx::query_as("select vrf_vni, sdn_zone from vpcs where id = $1")
            .bind(vpc_id)
            .fetch_one(server.pool())
            .await
            .expect("vpcs row");
    assert!(
        (1000..=16_777_215).contains(&vni),
        "VRF VNI from the IPAM window"
    );
    assert!(zone.starts_with("nx") && zone.len() == 8, "{zone}");
    // One reconcile job is queued with the create.
    let (jobs,): (i64,) = sqlx::query_as("select count(*) from jobs where resource_id = $1")
        .bind(vpc_id)
        .fetch_one(server.pool())
        .await
        .expect("jobs");
    assert_eq!(jobs, 1);
    // The spec reads back empty: the row is the spec.
    let g = get_json(&server, &format!("{vpc_base}/{vpc_id}"), Some(&token)).await;
    assert_eq!(g.status, StatusCode::OK, "{}", g.text);
    assert_eq!(g.json()["spec"], json!({}));
    assert_eq!(g.json()["phase"], "pending");

    // A subnet without a cidr: the first free /24 after the reserved four,
    // the VNI derived from the third octet, a derived VNet id, SNAT on.
    let r = post_json(
        &server,
        &sub_base,
        json!({"name": "sub-a", "parent_id": vpc_id, "spec": {}}),
        Some(&token),
    )
    .await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
    let sub_a = uuid_of(&r.json(), "resource_id");
    let (cidr, vni, vnet, ia): (String, i32, String, bool) = sqlx::query_as(
        "select cidr::text, vni, vnet_id, internet_access from subnets where id = $1",
    )
    .bind(sub_a)
    .fetch_one(server.pool())
    .await
    .expect("subnets row");
    assert_eq!(cidr, "172.16.4.0/24", "the first free /24");
    assert_eq!(vni, 4, "the VNI is the third octet");
    assert!(vnet.starts_with("nx") && vnet.len() == 8, "{vnet}");
    assert!(ia, "SNAT is on by default");
    // The spec reads back the stored allocation.
    let g = get_json(&server, &format!("{sub_base}/{sub_a}"), Some(&token)).await;
    assert_eq!(
        g.json()["spec"],
        json!({"cidr": "172.16.4.0/24", "vni": 4, "snat": true})
    );
    assert_eq!(g.json()["parent_id"], vpc_id.to_string());

    // A chosen /24, VNI and SNAT switch are honored.
    let r = post_json(
        &server,
        &sub_base,
        json!({"name": "sub-b", "parent_id": vpc_id,
               "spec": {"cidr": "172.16.10.0/24", "vni": 777, "snat": false}}),
        Some(&token),
    )
    .await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
    let sub_b = uuid_of(&r.json(), "resource_id");
    let (cidr, vni, ia): (String, i32, bool) =
        sqlx::query_as("select cidr::text, vni, internet_access from subnets where id = $1")
            .bind(sub_b)
            .fetch_one(server.pool())
            .await
            .expect("sub-b row");
    assert_eq!(cidr, "172.16.10.0/24");
    assert_eq!(vni, 777, "the chosen VNI is kept");
    assert!(!ia, "the SNAT switch is stored");

    // The next automatic allocation skips the reserved and the taken blocks.
    let r = post_json(
        &server,
        &sub_base,
        json!({"name": "sub-c", "parent_id": vpc_id, "spec": {}}),
        Some(&token),
    )
    .await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
    let sub_c = uuid_of(&r.json(), "resource_id");
    let (cidr, vni): (String, i32) =
        sqlx::query_as("select cidr::text, vni from subnets where id = $1")
            .bind(sub_c)
            .fetch_one(server.pool())
            .await
            .expect("sub-c row");
    assert_eq!(cidr, "172.16.5.0/24", "the next free /24");
    assert_eq!(vni, 5);
}

#[tokio::test]
async fn real_net_store_changes_snat_and_renames() {
    let Some(server) = TestServer::start_net().await else {
        return;
    };
    let (_u, token) = signed_in(&server, "tae", false).await;
    let p = project(&server, &token).await;
    let vpc_base = format!("/api/projects/{p}/vpc");
    let sub_base = format!("/api/projects/{p}/subnet");

    let r = post_json(
        &server,
        &vpc_base,
        json!({"name": "net", "spec": {}}),
        Some(&token),
    )
    .await;
    let vpc_id = uuid_of(&r.json(), "resource_id");
    let r = post_json(
        &server,
        &sub_base,
        json!({"name": "sub-a", "parent_id": vpc_id, "spec": {}}),
        Some(&token),
    )
    .await;
    let sub_a = uuid_of(&r.json(), "resource_id");
    let path = format!("{sub_base}/{sub_a}");

    // Only `snat` can change after the create: a spec edit answers 202,
    // bumps the generation, and the subnets column follows.
    let r = patch_json(
        &server,
        &path,
        json!({"spec": {"snat": false}}),
        Some(&token),
    )
    .await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
    let ia: bool = sqlx::query_scalar("select internet_access from subnets where id = $1")
        .bind(sub_a)
        .fetch_one(server.pool())
        .await
        .expect("internet_access");
    assert!(!ia, "the column follows the switch");
    let op = uuid_of(&r.json(), "operation_id");
    let o = get_json(&server, &format!("/api/operations/{op}"), Some(&token)).await;
    assert_eq!(o.json()["action"], "update");
    assert_eq!(o.json()["target_generation"], 2);
    // And back on, keeping the stored allocation intact.
    let r = patch_json(
        &server,
        &path,
        json!({"spec": {"snat": true}}),
        Some(&token),
    )
    .await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
    let (ia, cidr, vni): (bool, String, i32) =
        sqlx::query_as("select internet_access, cidr::text, vni from subnets where id = $1")
            .bind(sub_a)
            .fetch_one(server.pool())
            .await
            .expect("row");
    assert!(ia);
    assert_eq!(
        (cidr.as_str(), vni),
        ("172.16.4.0/24", 4),
        "the allocation is untouched"
    );
    let g = get_json(&server, &path, Some(&token)).await;
    assert_eq!(g.json()["generation"], 3);
    assert_eq!(
        g.json()["spec"],
        json!({"cidr": "172.16.4.0/24", "vni": 4, "snat": true})
    );

    // Renames answer 200, never queue an operation, and never bump the
    // generation, so Proxmox is not touched (PRJ-05) — for subnets and VPCs.
    let r = patch_json(&server, &path, json!({"name": "sub-a2"}), Some(&token)).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert!(r.json()["operation_id"].is_null());
    let g = get_json(&server, &path, Some(&token)).await;
    assert_eq!(g.json()["name"], "sub-a2");
    assert_eq!(g.json()["generation"], 3);
    let r = patch_json(
        &server,
        &format!("{vpc_base}/{vpc_id}"),
        json!({"name": "net2"}),
        Some(&token),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert!(r.json()["operation_id"].is_null());
}
