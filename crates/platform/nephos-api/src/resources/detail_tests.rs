//! Tests of `ResourceDetail.current_operation_id` (#182): the detail page finds
//! the newest operation of a resource without a URL parameter, so its steps
//! survive a refresh, a new tab or a visit from the list.
//!
//! Reuses the harness of [`super::tests`] (same fresh-database-per-test pattern).

use axum::http::StatusCode;
use serde_json::json;
use uuid::Uuid;

use super::tests::{TestServer, get_json, patch_json, post_json, project, signed_in, uuid_of};

/// A resource inserted straight into the table has no operation at all.
#[tokio::test]
async fn detail_has_no_operation_before_any_write() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (_u, token) = signed_in(&server, "tae", false).await;
    let p = project(&server, &token).await;
    // The fake spec store reads `fake_specs`; create it so the detail reads work.
    sqlx::query("create table if not exists fake_specs (id uuid primary key, spec jsonb not null)")
        .execute(server.pool())
        .await
        .expect("create the scratch table");
    let rid = Uuid::now_v7();
    sqlx::query(
        "insert into resources (id, project_id, kind, name) values ($1, $2, 'vm', 'direct')",
    )
    .bind(rid)
    .bind(p)
    .execute(server.pool())
    .await
    .expect("insert a resource");
    let r = get_json(
        &server,
        &format!("/api/projects/{p}/vm/{rid}"),
        Some(&token),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert!(r.json()["current_operation_id"].is_null());
}

/// A resource created through the API shows its create operation.
#[tokio::test]
async fn detail_shows_the_create_operation() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (_u, token) = signed_in(&server, "tae", false).await;
    let p = project(&server, &token).await;
    let r = post_json(
        &server,
        &format!("/api/projects/{p}/vm"),
        json!({"name": "web", "spec": {"vcpu": 2}}),
        Some(&token),
    )
    .await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
    let rid = uuid_of(&r.json(), "resource_id");
    let op = uuid_of(&r.json(), "operation_id");
    let g = get_json(
        &server,
        &format!("/api/projects/{p}/vm/{rid}"),
        Some(&token),
    )
    .await;
    assert_eq!(g.status, StatusCode::OK, "{}", g.text);
    assert_eq!(g.json()["current_operation_id"], op.to_string());
}

/// After a spec change the detail shows the newest operation, not the create one.
#[tokio::test]
async fn detail_shows_the_newest_operation_after_a_patch() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (_u, token) = signed_in(&server, "tae", false).await;
    let p = project(&server, &token).await;
    let r = post_json(
        &server,
        &format!("/api/projects/{p}/vm"),
        json!({"name": "web", "spec": {"vcpu": 2}}),
        Some(&token),
    )
    .await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
    let rid = uuid_of(&r.json(), "resource_id");
    let create_op = uuid_of(&r.json(), "operation_id");
    let path = format!("/api/projects/{p}/vm/{rid}");
    let up = patch_json(&server, &path, json!({"spec": {"vcpu": 4}}), Some(&token)).await;
    assert_eq!(up.status, StatusCode::ACCEPTED, "{}", up.text);
    let patch_op = uuid_of(&up.json(), "operation_id");
    let g = get_json(&server, &path, Some(&token)).await;
    assert_eq!(g.status, StatusCode::OK, "{}", g.text);
    assert_eq!(g.json()["current_operation_id"], patch_op.to_string());
    assert_ne!(g.json()["current_operation_id"], create_op.to_string());
}
