//! Auth matrix tests for `GET|PUT /api/auth/providers/{id}/group-mappings`.

use super::oidc_group_mappings_tests::*;
use axum::http::StatusCode;
use serde_json::json;

#[tokio::test]
async fn admin_cookie_and_admin_pat_succeed() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let server = &server;
    let pool = server.pool();
    let _admin = create_user(&server.state, "admin", PASSWORD, true).await;
    let provider = create_provider(pool, "prov-admin", true, Some("groups")).await;
    let path = provider_path(provider);

    let cookie = sign_in(server, "admin", PASSWORD).await;
    let response = get_json(server, &path, Some(&cookie)).await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text);

    let token = create_api_token(server, &cookie).await;
    let response = put_json_bearer(server, &path, json!({ "mappings": [] }), &token).await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text);
}

#[tokio::test]
async fn missing_credentials_return_401() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let server = &server;
    let pool = server.pool();
    let _provider = create_provider(pool, "prov-missing", true, None).await;
    let path = provider_path(_provider);

    let response = get_json(server, &path, None).await;
    assert_eq!(
        response.status,
        StatusCode::UNAUTHORIZED,
        "{}",
        response.text
    );
    let response = put_json(server, &path, json!({ "mappings": [] }), None).await;
    assert_eq!(
        response.status,
        StatusCode::UNAUTHORIZED,
        "{}",
        response.text
    );
}

#[tokio::test]
async fn expired_credentials_return_401() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let server = &server;
    let pool = server.pool();
    let _admin = create_user(&server.state, "admin", PASSWORD, true).await;
    let provider = create_provider(pool, "prov-exp", true, None).await;
    let path = provider_path(provider);
    let cookie = sign_in(server, "admin", PASSWORD).await;
    let token = expired_token(server, &cookie).await;

    let response = get_json(server, &path, None).await;
    assert_eq!(
        response.status,
        StatusCode::UNAUTHORIZED,
        "{}",
        response.text
    );
    let response = put_json_bearer(server, &path, json!({ "mappings": [] }), &token).await;
    assert_eq!(
        response.status,
        StatusCode::UNAUTHORIZED,
        "{}",
        response.text
    );
}

#[tokio::test]
async fn non_admin_cookie_and_pat_return_403() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let server = &server;
    let pool = server.pool();
    let _user = create_user(&server.state, "user", PASSWORD, false).await;
    let provider = create_provider(pool, "prov-user", true, None).await;
    let path = provider_path(provider);

    let cookie = sign_in(server, "user", PASSWORD).await;
    let response = get_json(server, &path, Some(&cookie)).await;
    assert_eq!(response.status, StatusCode::FORBIDDEN, "{}", response.text);

    let token = create_api_token(server, &cookie).await;
    let response = put_json_bearer(server, &path, json!({ "mappings": [] }), &token).await;
    assert_eq!(response.status, StatusCode::FORBIDDEN, "{}", response.text);
}

#[tokio::test]
async fn project_owner_is_not_an_admin_and_returns_403() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let server = &server;
    let pool = server.pool();
    let owner = create_user(&server.state, "owner", PASSWORD, false).await;
    let project = create_project(pool, "owner-project", owner.id).await;
    let provider = create_provider(pool, "prov-owner", true, None).await;
    let path = provider_path(provider);

    let cookie = sign_in(server, "owner", PASSWORD).await;
    let response = get_json(server, &path, Some(&cookie)).await;
    assert_eq!(response.status, StatusCode::FORBIDDEN, "{}", response.text);
    let response = put_json(
        server,
        &path,
        json!({ "mappings": [{ "group_name": "g", "project_id": project, "role": "viewer" }] }),
        Some(&cookie),
    )
    .await;
    assert_eq!(response.status, StatusCode::FORBIDDEN, "{}", response.text);
}
