//! End-to-end tests of the `vpc` and `subnet` spec stores, part 2: refusals
//! (issue #188). Shares the harness of `tests.rs`.

use axum::http::StatusCode;
use serde_json::{Value, json};

use super::vpc::bare_resource;
use super::{TestServer, get_json, patch_json, post_json, project, signed_in, uuid_of};

#[tokio::test]
async fn real_net_store_refuses_bad_net_specs() {
    let Some(server) = TestServer::start_net().await else {
        return;
    };
    let (_u, token) = signed_in(&server, "tae", false).await;
    let p = project(&server, &token).await;
    let vpc_base = format!("/api/projects/{p}/vpc");
    let sub_base = format!("/api/projects/{p}/subnet");

    // A VPC spec has no fields; anything but the empty object is refused,
    // and a missing spec is 400.
    for (body, why) in [
        (json!({"name": "vpc-x", "spec": {"vni": 1}}), "a spec field"),
        (
            json!({"name": "vpc-x", "spec": "nope"}),
            "a non-object spec",
        ),
        (json!({"name": "vpc-x", "spec": [1]}), "an array spec"),
        (json!({"name": "vpc-y"}), "a missing spec"),
    ] {
        let expected = if body.get("spec").is_none() {
            StatusCode::BAD_REQUEST
        } else {
            StatusCode::UNPROCESSABLE_ENTITY
        };
        let r = post_json(&server, &vpc_base, body, Some(&token)).await;
        assert_eq!(r.status, expected, "{why}: {}", r.text);
    }
    let r = post_json(
        &server,
        &vpc_base,
        json!({"name": "net", "spec": {}}),
        Some(&token),
    )
    .await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
    let vpc_id = uuid_of(&r.json(), "resource_id");
    let vpc_vni: i32 = sqlx::query_scalar("select vrf_vni from vpcs where id = $1")
        .bind(vpc_id)
        .fetch_one(server.pool())
        .await
        .expect("vpc vni");

    // A subnet needs a live VPC parent in the same project.
    let r = post_json(
        &server,
        &sub_base,
        json!({"name": "sub-x", "spec": {}}),
        Some(&token),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.text);
    let vm = bare_resource(server.pool(), p, "vm", "vm-x").await;
    let r = post_json(
        &server,
        &sub_base,
        json!({"name": "sub-x", "parent_id": vm, "spec": {}}),
        Some(&token),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.text);
    // A VPC whose vpcs row is not committed yet refuses subnets.
    let bare_vpc = bare_resource(server.pool(), p, "vpc", "vpc-bare").await;
    let r = post_json(
        &server,
        &sub_base,
        json!({"name": "sub-x", "parent_id": bare_vpc, "spec": {}}),
        Some(&token),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.text);

    // The first subnet claims 172.16.10.0/24 (VNI 10 by derivation).
    let r = post_json(
        &server,
        &sub_base,
        json!({"name": "sub-a", "parent_id": vpc_id,
               "spec": {"cidr": "172.16.10.0/24"}}),
        Some(&token),
    )
    .await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
    let sub_a = uuid_of(&r.json(), "resource_id");
    let path = format!("{sub_base}/{sub_a}");

    async fn refused(server: &TestServer, token: &str, sub_base: &str, body: Value, why: &str) {
        let r = post_json(server, sub_base, body, Some(token)).await;
        assert_eq!(
            r.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{why}: {}",
            r.text
        );
    }
    // Bad /24s (NET-02, NET-09, NET-10).
    refused(
        &server,
        &token,
        &sub_base,
        json!({"name": "s1", "parent_id": vpc_id, "spec": {"cidr": "172.16.2.0/24"}}),
        "reserved octet",
    )
    .await;
    refused(
        &server,
        &token,
        &sub_base,
        json!({"name": "s2", "parent_id": vpc_id, "spec": {"cidr": "10.0.0.0/24"}}),
        "outside the range",
    )
    .await;
    refused(
        &server,
        &token,
        &sub_base,
        json!({"name": "s3", "parent_id": vpc_id, "spec": {"cidr": "172.16.10.0/16"}}),
        "not a /24",
    )
    .await;
    refused(
        &server,
        &token,
        &sub_base,
        json!({"name": "s4", "parent_id": vpc_id, "spec": {"cidr": "172.16.10.5/24"}}),
        "host bits",
    )
    .await;
    refused(
        &server,
        &token,
        &sub_base,
        json!({"name": "s5", "parent_id": vpc_id, "spec": {"cidr": 5}}),
        "not a string",
    )
    .await;
    refused(
        &server,
        &token,
        &sub_base,
        json!({"name": "s6", "parent_id": vpc_id, "spec": {"cidr": "172.16.10.0/24"}}),
        "already allocated",
    )
    .await;
    // Bad VNIs (NET-06): out of bounds, held by the VPC's VRF, held by a subnet,
    // not a number.
    for (vni, why) in [
        (json!(0), "zero"),
        (json!(-1), "negative"),
        (json!(20_000_000), "above 2^24"),
        (json!(vpc_vni), "held by the VPC"),
        (json!(10), "held by a subnet"),
        (json!("7"), "not a number"),
    ] {
        refused(
            &server,
            &token,
            &sub_base,
            json!({"name": "vn", "parent_id": vpc_id, "spec": {"vni": vni}}),
            why,
        )
        .await;
    }
    // Unknown fields and a non-boolean SNAT.
    refused(
        &server,
        &token,
        &sub_base,
        json!({"name": "s7", "parent_id": vpc_id, "spec": {"bogus": 1}}),
        "unknown field",
    )
    .await;
    refused(
        &server,
        &token,
        &sub_base,
        json!({"name": "s8", "parent_id": vpc_id, "spec": {"snat": "yes"}}),
        "snat not a boolean",
    )
    .await;
    refused(
        &server,
        &token,
        &sub_base,
        json!({"name": "s9", "parent_id": vpc_id, "spec": "nope"}),
        "spec not an object",
    )
    .await;
    // Nothing but sub-a was created.
    let n: i64 = sqlx::query_scalar("select count(*) from subnets")
        .fetch_one(server.pool())
        .await
        .expect("count");
    assert_eq!(n, 1);

    // PATCH: `cidr` and `vni` are immutable, a bad `snat` is refused, and a
    // VPC spec edit is refused (its spec has no fields).
    for (spec, why) in [
        (json!({"cidr": "172.16.11.0/24"}), "cidr immutable"),
        (json!({"vni": 77}), "vni immutable"),
        (json!({"snat": "yes"}), "bad snat"),
    ] {
        let r = patch_json(&server, &path, json!({"spec": spec}), Some(&token)).await;
        assert_eq!(
            r.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{why}: {}",
            r.text
        );
    }
    let r = patch_json(
        &server,
        &format!("{vpc_base}/{vpc_id}"),
        json!({"spec": {"vni": 5}}),
        Some(&token),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.text);
    // The generation was not bumped by any of the refused edits.
    let g = get_json(&server, &path, Some(&token)).await;
    assert_eq!(g.json()["generation"], 1);
}
