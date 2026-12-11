//! GET tests for `GET /api/auth/providers/{id}/group-mappings`.

use super::oidc_group_mappings_tests::*;
use axum::http::StatusCode;
use serde_json::json;
use uuid::Uuid;

#[tokio::test]
async fn get_returns_live_mappings_sorted_by_group_then_project() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let server = &server;
    let pool = server.pool();
    let admin = create_user(&server.state, "admin", PASSWORD, true).await;
    let provider = create_provider(pool, "prov-get", true, None).await;
    let path = provider_path(provider);

    let alpha = create_project(pool, "alpha", admin.id).await;
    let beta = create_project(pool, "beta", admin.id).await;
    let gamma = create_project(pool, "gamma", admin.id).await;

    let actor = actor(admin.id);
    // Add mappings including one for beta, then delete beta.
    nephos_store::oidc_group_mappings::replace_mappings(
        pool,
        &actor,
        provider,
        &[
            store_mapping("zebra", gamma, "owner"),
            store_mapping("alpha", alpha, "member"),
            store_mapping("alpha", beta, "viewer"),
            store_mapping("Alpha", alpha, "viewer"),
        ],
    )
    .await
    .expect("replace");
    nephos_store::projects::delete_project(pool, beta)
        .await
        .expect("delete project");

    let cookie = sign_in(server, "admin", PASSWORD).await;
    let response = get_json(server, &path, Some(&cookie)).await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text);
    let mappings = mappings_of(&response.json());
    assert_eq!(mappings.len(), 3);
    // Sorted by group name then project UUID (C collation): "Alpha" < "alpha" < "zebra".
    assert_eq!(mappings[0]["group_name"], "Alpha");
    assert_eq!(mappings[1]["group_name"], "alpha");
    assert_eq!(mappings[2]["group_name"], "zebra");
    // beta's mapping was filtered out (deleting project).
    assert!(
        !mappings
            .iter()
            .any(|m| m["project_id"].as_str() == Some(&beta.to_string()))
    );
}

#[tokio::test]
async fn get_unknown_provider_returns_404() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let server = &server;
    let path = provider_path(Uuid::nil());
    create_user(&server.state, "admin", PASSWORD, true).await;
    let cookie = sign_in(server, "admin", PASSWORD).await;
    let response = get_json(server, &path, Some(&cookie)).await;
    assert_eq!(response.status, StatusCode::NOT_FOUND, "{}", response.text);
}

#[tokio::test]
async fn get_provider_with_no_claim_or_disabled_can_be_configured() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let server = &server;
    let pool = server.pool();
    let admin = create_user(&server.state, "admin", PASSWORD, true).await;
    // Disabled provider with no claim: still configurable.
    let provider = create_provider(pool, "prov-disabled", false, None).await;
    let path = provider_path(provider);

    let cookie = sign_in(server, "admin", PASSWORD).await;
    // Uuid::nil() project is missing → 404, but the provider itself is configurable.
    let response = put_json(
        server,
        &path,
        json!({ "mappings": [{ "group_name": "g", "project_id": Uuid::nil(), "role": "viewer" }] }),
        Some(&cookie),
    )
    .await;
    assert_eq!(response.status, StatusCode::NOT_FOUND, "{}", response.text);

    // Now with a real project it succeeds.
    let project = create_project(pool, "p", admin.id).await;
    let response = put_json(
        server,
        &path,
        json!({ "mappings": [{ "group_name": "g", "project_id": project, "role": "viewer" }] }),
        Some(&cookie),
    )
    .await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text);
}
