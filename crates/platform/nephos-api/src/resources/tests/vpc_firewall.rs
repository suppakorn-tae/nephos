//! End-to-end tests of the VPC firewall routes (issue #372), through the real
//! router and a real database with the network spec stores wired.

use axum::http::StatusCode;
use serde_json::json;
use uuid::Uuid;

use super::{TestServer, get_json, post_json, project, put_json, signed_in, uuid_of};

/// A VPC in `p`, created through the API so its `vpcs` row exists.
async fn create_vpc(server: &TestServer, token: &str, p: Uuid, name: &str) -> Uuid {
    let r = post_json(
        server,
        &format!("/api/projects/{p}/vpc"),
        json!({"name": name, "spec": {}}),
        Some(token),
    )
    .await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
    uuid_of(&r.json(), "resource_id")
}

/// Adds `user` to project `p` with `role`.
async fn add_member(server: &TestServer, p: Uuid, user: Uuid, role: &str) {
    sqlx::query(
        "insert into project_members (project_id, user_id, role) values ($1, $2, $3::project_role)",
    )
    .bind(p)
    .bind(user)
    .bind(role)
    .execute(server.pool())
    .await
    .expect("add member");
}

fn firewall_path(p: Uuid, vpc: Uuid) -> String {
    format!("/api/projects/{p}/vpcs/{vpc}/firewall")
}

#[tokio::test]
async fn viewer_can_read() {
    let Some(server) = TestServer::start_net().await else {
        return;
    };
    let (_o, owner) = signed_in(&server, "owner", false).await;
    let p = project(&server, &owner).await;
    let vpc = create_vpc(&server, &owner, p, "net").await;
    let (viewer, viewer_token) = signed_in(&server, "viewer", false).await;
    add_member(&server, p, viewer.id, "viewer").await;

    let r = get_json(&server, &firewall_path(p, vpc), Some(&viewer_token)).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let body = r.json();
    assert_eq!(body["inbound"], json!([]));
    assert_eq!(body["outbound"], json!([]));
    assert_eq!(body["defaults"], "allow inside and outbound, deny inbound");
}

#[tokio::test]
async fn viewer_cannot_write() {
    let Some(server) = TestServer::start_net().await else {
        return;
    };
    let (_o, owner) = signed_in(&server, "owner", false).await;
    let p = project(&server, &owner).await;
    let vpc = create_vpc(&server, &owner, p, "net").await;
    let (viewer, viewer_token) = signed_in(&server, "viewer", false).await;
    add_member(&server, p, viewer.id, "viewer").await;

    let r = put_json(
        &server,
        &firewall_path(p, vpc),
        json!({"inbound": [], "outbound": []}),
        Some(&viewer_token),
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.text);
}

#[tokio::test]
async fn put_replaces_both_and_bumps_generation() {
    let Some(server) = TestServer::start_net().await else {
        return;
    };
    let (_o, owner) = signed_in(&server, "owner", false).await;
    let p = project(&server, &owner).await;
    let vpc = create_vpc(&server, &owner, p, "net").await;
    let (gen0,): (i64,) = sqlx::query_as("select generation from resources where id = $1")
        .bind(vpc)
        .fetch_one(server.pool())
        .await
        .expect("generation");

    let r = put_json(
        &server,
        &firewall_path(p, vpc),
        json!({
            "inbound": [{"action": "accept", "protocol": "tcp", "peer": "10.10.40.0/24",
                         "ports": "22", "comment": "ssh"}],
            "outbound": [{"action": "drop", "protocol": "udp"}]
        }),
        Some(&owner),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let body = r.json();
    assert_eq!(body["inbound"][0]["action"], "accept");
    assert_eq!(body["inbound"][0]["protocol"], "tcp");
    assert_eq!(body["inbound"][0]["peer"], "10.10.40.0/24");
    assert_eq!(body["inbound"][0]["ports"], "22");
    assert_eq!(body["inbound"][0]["comment"], "ssh");
    assert_eq!(body["outbound"][0]["action"], "drop");
    assert_eq!(body["outbound"][0]["protocol"], "udp");
    assert_eq!(body["defaults"], "allow inside and outbound, deny inbound");

    // The generation moved by one and an update operation targets it.
    let (gen1,): (i64,) = sqlx::query_as("select generation from resources where id = $1")
        .bind(vpc)
        .fetch_one(server.pool())
        .await
        .expect("generation");
    assert_eq!(gen1, gen0 + 1);
    let (op_id, action, target): (Uuid, String, i64) = sqlx::query_as(
        "select id, action, target_generation from operations \
         where resource_id = $1 and action = 'update'",
    )
    .bind(vpc)
    .fetch_one(server.pool())
    .await
    .expect("update operation");
    assert_eq!(action, "update");
    assert_eq!(target, gen1);

    // The reconcile job points at that operation, so the provider converges.
    let (job_op,): (Uuid,) = sqlx::query_as(
        "select operation_id from jobs where resource_id = $1 and job_type = 'reconcile'",
    )
    .bind(vpc)
    .fetch_one(server.pool())
    .await
    .expect("reconcile job");
    assert_eq!(job_op, op_id);
}

#[tokio::test]
async fn bad_port_is_400_with_index() {
    let Some(server) = TestServer::start_net().await else {
        return;
    };
    let (_o, owner) = signed_in(&server, "owner", false).await;
    let p = project(&server, &owner).await;
    let vpc = create_vpc(&server, &owner, p, "net").await;

    // The second inbound rule has a descending port range.
    let r = put_json(
        &server,
        &firewall_path(p, vpc),
        json!({
            "inbound": [
                {"action": "accept", "protocol": "tcp", "ports": "22"},
                {"action": "accept", "protocol": "tcp", "ports": "9000-8000"}
            ]
        }),
        Some(&owner),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.text);
    let body = r.json();
    let error = body["error"].as_str().expect("an error message");
    assert!(error.contains("rule 1"), "{error}");
}

#[tokio::test]
async fn other_projects_vpc_is_404() {
    let Some(server) = TestServer::start_net().await else {
        return;
    };
    let (_o, owner) = signed_in(&server, "owner", false).await;
    let p_a = project(&server, &owner).await;
    let vpc_in_a = create_vpc(&server, &owner, p_a, "net").await;

    // A second project, and a user who belongs to it but not to the first.
    let r = post_json(
        &server,
        "/api/projects",
        json!({"name": "beta"}),
        Some(&owner),
    )
    .await;
    let p_b = uuid_of(&r.json(), "id");
    let (intruder, intruder_token) = signed_in(&server, "intruder", false).await;
    add_member(&server, p_b, intruder.id, "member").await;

    // The VPC lives in alpha. Reaching it through alpha answers 404 to a
    // non-member; through beta the VPC is not there, so 404 as well.
    let in_a = firewall_path(p_a, vpc_in_a);
    assert_eq!(
        get_json(&server, &in_a, Some(&intruder_token)).await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        put_json(
            &server,
            &in_a,
            json!({"inbound": [], "outbound": []}),
            Some(&intruder_token)
        )
        .await
        .status,
        StatusCode::NOT_FOUND
    );
    let in_b = firewall_path(p_b, vpc_in_a);
    assert_eq!(
        get_json(&server, &in_b, Some(&intruder_token)).await.status,
        StatusCode::NOT_FOUND
    );
}
