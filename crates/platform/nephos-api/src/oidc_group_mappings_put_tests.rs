//! PUT success tests for `PUT /api/auth/providers/{id}/group-mappings`.

use super::oidc_group_mappings_tests::*;
use axum::http::StatusCode;
use serde_json::json;
use uuid::Uuid;

#[tokio::test]
async fn put_all_roles_including_owner() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let server = &server;
    let pool = server.pool();
    let admin = create_user(&server.state, "admin", PASSWORD, true).await;
    let provider = create_provider(pool, "prov-roles", true, None).await;
    let path = provider_path(provider);

    let alpha = create_project(pool, "alpha", admin.id).await;
    let beta = create_project(pool, "beta", admin.id).await;
    // admin is already an owner of alpha and beta via create_project.

    let cookie = sign_in(server, "admin", PASSWORD).await;
    let response = put_json(
        server,
        &path,
        json!({ "mappings": [
            { "group_name": "admins", "project_id": alpha, "role": "owner" },
            { "group_name": "devs", "project_id": beta, "role": "member" },
            { "group_name": "guests", "project_id": alpha, "role": "viewer" },
        ] }),
        Some(&cookie),
    )
    .await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text);
    let mappings = mappings_of(&response.json());
    assert_eq!(mappings.len(), 3);
}

#[tokio::test]
async fn put_empty_array_clears_the_set() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let server = &server;
    let pool = server.pool();
    let admin = create_user(&server.state, "admin", PASSWORD, true).await;
    let provider = create_provider(pool, "prov-clear", true, None).await;
    let path = provider_path(provider);
    let project = create_project(pool, "p", admin.id).await;
    // admin is already an owner of p via create_project.

    let actor = actor(admin.id);
    nephos_store::oidc_group_mappings::replace_mappings(
        pool,
        &actor,
        provider,
        &[store_mapping("g", project, "owner")],
    )
    .await
    .expect("seed");

    let cookie = sign_in(server, "admin", PASSWORD).await;
    let response = put_json(server, &path, json!({ "mappings": [] }), Some(&cookie)).await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text);
    assert_eq!(mappings_of(&response.json()).len(), 0);
    let response = get_json(server, &path, Some(&cookie)).await;
    assert_eq!(mappings_of(&response.json()).len(), 0);
}

#[tokio::test]
async fn identical_put_is_idempotent_and_emits_no_new_audit() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let server = &server;
    let pool = server.pool();
    let admin = create_user(&server.state, "admin", PASSWORD, true).await;
    let provider = create_provider(pool, "prov-idem", true, None).await;
    let path = provider_path(provider);
    let project = create_project(pool, "p", admin.id).await;
    // admin is already an owner of p via create_project.

    let body =
        json!({ "mappings": [{ "group_name": "g", "project_id": project, "role": "member" }] });
    let cookie = sign_in(server, "admin", PASSWORD).await;
    let response = put_json(server, &path, body.clone(), Some(&cookie)).await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text);
    let first = audit_count(pool, provider).await;

    let response = put_json(server, &path, body, Some(&cookie)).await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text);
    assert_eq!(
        audit_count(pool, provider).await,
        first,
        "identical PUT adds no audit row"
    );
}

#[tokio::test]
async fn failed_replacement_leaves_prior_set_intact() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let server = &server;
    let pool = server.pool();
    let admin = create_user(&server.state, "admin", PASSWORD, true).await;
    let provider = create_provider(pool, "prov-fail", true, None).await;
    let path = provider_path(provider);
    let alpha = create_project(pool, "alpha", admin.id).await;
    let _beta = create_project(pool, "beta", admin.id).await;
    // admin is already an owner of alpha and beta via create_project.

    let cookie = sign_in(server, "admin", PASSWORD).await;
    let good = json!({ "mappings": [{ "group_name": "g", "project_id": alpha, "role": "owner" }] });
    let response = put_json(server, &path, good.clone(), Some(&cookie)).await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text);

    // A replacement that references a missing project must fail and keep the prior set.
    let bad =
        json!({ "mappings": [{ "group_name": "g", "project_id": Uuid::nil(), "role": "owner" }] });
    let response = put_json(server, &path, bad, Some(&cookie)).await;
    assert_eq!(response.status, StatusCode::NOT_FOUND, "{}", response.text);

    let response = get_json(server, &path, Some(&cookie)).await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text);
    let mappings = mappings_of(&response.json());
    assert_eq!(mappings.len(), 1);
    assert_eq!(
        mappings[0]["project_id"].as_str().map(|s| s.to_owned()),
        Some(alpha.to_string())
    );
}
