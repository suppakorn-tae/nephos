//! Tests the generic security group routes against a migrated database.

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{
    TestResponse, TestServer, delete_json, get_json, patch_json, post_json, project, signed_in,
    uuid_of,
};
use crate::resources::{KindSpecs, SecgroupSpecStore};

/// A live-reference scan that finds nothing: the delete route fails closed
/// without a scanner, so these tests install a clean one.
struct FakeSecGroupRefs(Vec<u32>);

#[async_trait::async_trait]
impl crate::secgroup_refs::SecGroupRefs for FakeSecGroupRefs {
    async fn live_references(&self, vmids: &[u32], _group: &str) -> pve_client::Result<Vec<u32>> {
        Ok(vmids
            .iter()
            .copied()
            .filter(|vmid| self.0.contains(vmid))
            .collect())
    }
}

async fn setup() -> Option<(TestServer, String, Uuid)> {
    let server = TestServer::start_with_state(|state| {
        state
            .with_kind_specs(KindSpecs::new().with(Arc::new(SecgroupSpecStore)))
            .with_secgroup_refs(Arc::new(FakeSecGroupRefs(Vec::new())))
    })
    .await?;
    let (_, token) = signed_in(&server, "group-owner", false).await;
    let project = project(&server, &token).await;
    Some((server, token, project))
}

async fn create(server: &TestServer, token: &str, project: Uuid, name: &str, rules: Value) -> Uuid {
    let path = format!("/api/projects/{project}/secgroup");
    let body = json!({ "name": name, "spec": {"rules": rules} });
    let response = post_json(server, &path, body, Some(token)).await;
    assert_eq!(response.status, StatusCode::ACCEPTED, "{}", response.text);
    uuid_of(&response.json(), "resource_id")
}

fn assert_invalid(response: TestResponse, field: &str) {
    assert_eq!(
        response.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        response.text
    );
    assert!(response.text.contains(field), "{}", response.text);
}

#[tokio::test]
async fn generic_routes_store_ordered_rules_and_request_delete() {
    let Some((server, token, project)) = setup().await else {
        return;
    };
    let peer = create(&server, &token, project, "peer", json!([])).await;
    let group = create(
        &server, &token, project, "group",
        json!([
            {"direction":"in", "protocol":"tcp", "ports":"65535", "peer_group_id":peer},
            {"direction":"out", "action":"drop", "protocol":"udp", "ports":"1-65535", "peer_cidr":"10.10.40.1/24"},
            {"direction":"in", "action":"reject", "protocol":"icmp"}
        ]),
    ).await;
    let path = format!("/api/projects/{project}/secgroup/{group}");
    let read = get_json(&server, &path, Some(&token)).await.json();
    let rules = &read["spec"]["rules"];
    assert_eq!(rules[0]["peer_group_id"], json!(peer));
    assert_eq!(rules[0]["ports"], "65535");
    assert_eq!(rules[1]["peer_cidr"], "10.10.40.0/24");
    assert_eq!(rules[1]["ports"], "1-65535");
    assert_eq!(rules[2]["action"], "reject");

    let patch = json!({"name":"renamed", "spec":{"rules":[]}});
    let patch = patch_json(&server, &path, patch, Some(&token)).await;
    assert_eq!(patch.status, StatusCode::ACCEPTED, "{}", patch.text);
    let detail = get_json(&server, &path, Some(&token)).await.json();
    assert_eq!(detail["name"], "renamed");
    assert_eq!(detail["spec"]["rules"], json!([]));

    let first = delete_json(&server, &path, Some(&token)).await;
    assert_eq!(first.status, StatusCode::ACCEPTED, "{}", first.text);
    let retry = delete_json(&server, &path, Some(&token)).await;
    assert_eq!(retry.status, StatusCode::ACCEPTED, "{}", retry.text);
    assert_eq!(retry.json()["operation_id"], first.json()["operation_id"]);
}

#[tokio::test]
async fn invalid_rule_fields_and_rule_limit_are_refused() {
    let Some((server, token, project)) = setup().await else {
        return;
    };
    let path = format!("/api/projects/{project}/secgroup");
    let icmp_ports = json!({"direction":"in", "protocol":"icmp", "ports":"22"});
    let invalid_cidr = json!({"direction":"in", "protocol":"tcp", "peer_cidr":"missing-mask"});
    let too_many = vec![json!({"direction":"in", "protocol":"any"}); 101];
    for (rules, field) in [
        (vec![icmp_ports], "rules[0].ports"),
        (vec![invalid_cidr], "rules[0].peer_cidr"),
        (too_many, "too many rules"),
    ] {
        let body = json!({"spec":{"rules":rules}});
        assert_invalid(post_json(&server, &path, body, Some(&token)).await, field);
    }
}

#[tokio::test]
async fn failed_update_keeps_previous_rules_and_refuses_foreign_or_deleting_peers() {
    let Some((server, token, own)) = setup().await else {
        return;
    };
    let (_, outsider) = signed_in(&server, "other-owner", false).await;
    let foreign = post_json(
        &server,
        "/api/projects",
        json!({"name":"beta"}),
        Some(&outsider),
    )
    .await;
    assert_eq!(foreign.status, StatusCode::CREATED, "{}", foreign.text);
    let foreign = uuid_of(&foreign.json(), "id");
    let foreign_peer = create(&server, &outsider, foreign, "foreign-peer", json!([])).await;
    let deleting_peer = create(&server, &token, own, "deleting-peer", json!([])).await;
    let peer_path = format!("/api/projects/{own}/secgroup/{deleting_peer}");
    assert_eq!(
        delete_json(&server, &peer_path, Some(&token)).await.status,
        StatusCode::ACCEPTED
    );
    let original = json!([{"direction":"out", "protocol":"tcp"}]);
    let group = create(&server, &token, own, "group", original).await;
    let path = format!("/api/projects/{own}/secgroup/{group}");
    for peer in [foreign_peer, deleting_peer, group] {
        let rule = json!({"direction":"in", "protocol":"tcp", "peer_group_id":peer});
        let patch = json!({"spec":{"rules":[rule]}});
        assert_invalid(
            patch_json(&server, &path, patch, Some(&token)).await,
            "rules[0].peer_group_id",
        );
    }
    let detail = get_json(&server, &path, Some(&token)).await.json();
    assert_eq!(detail["spec"]["rules"][0]["direction"], "out");
}
