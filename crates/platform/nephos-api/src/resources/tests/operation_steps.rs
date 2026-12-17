//! Tests that the operation route shows why a `wait` step waits.

use axum::http::StatusCode;
use serde_json::json;

use super::{TestServer, get_json, post_json, project, signed_in, uuid_of};

#[tokio::test]
async fn operation_steps_carry_the_wait_reason() {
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
    let op = uuid_of(&r.json(), "operation_id");
    sqlx::query(
        "insert into operation_steps (operation_id, seq, name, started_at, finished_at, outcome, detail)
         values ($1, 0, 'place', now(), now(), 'ok', null),
                ($1, 1, 'wait', now(), now(), 'ok', '{\"reason\": \"waiting for the VPC\", \"count\": 2}')",
    )
    .bind(op)
    .execute(server.pool())
    .await
    .expect("steps");

    let o = get_json(&server, &format!("/api/operations/{op}"), Some(&token)).await;
    assert_eq!(o.status, StatusCode::OK, "{}", o.text);
    let steps = o.json()["steps"].clone();
    assert_eq!(steps[0]["name"], "place");
    assert!(steps[0]["reason"].is_null(), "{steps}");
    assert_eq!(steps[1]["name"], "wait");
    assert_eq!(steps[1]["reason"], "waiting for the VPC");
}
