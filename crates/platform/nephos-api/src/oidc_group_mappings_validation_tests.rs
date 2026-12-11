//! 400 validation table tests for `PUT /api/auth/providers/{id}/group-mappings`.

use super::oidc_group_mappings_tests::*;
use axum::http::StatusCode;
use serde_json::json;
use uuid::Uuid;

#[tokio::test]
async fn malformed_body_returns_400() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let server = &server;
    let pool = server.pool();
    let _admin = create_user(&server.state, "admin", PASSWORD, true).await;
    let provider = create_provider(pool, "prov-mal", true, None).await;
    let path = provider_path(provider);
    let cookie = sign_in(server, "admin", PASSWORD).await;

    let response = put_raw(
        server,
        &path,
        b"not json".to_vec(),
        "application/json",
        Some(&cookie),
    )
    .await;
    assert_eq!(
        response.status,
        StatusCode::BAD_REQUEST,
        "{}",
        response.text
    );
}

#[tokio::test]
async fn unknown_fields_return_400() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let server = &server;
    let pool = server.pool();
    let _admin = create_user(&server.state, "admin", PASSWORD, true).await;
    let provider = create_provider(pool, "prov-uf", true, None).await;
    let path = provider_path(provider);
    // admin is already an owner of p via create_project.
    let cookie = sign_in(server, "admin", PASSWORD).await;

    // Unknown top-level field.
    let response = put_json(
        server,
        &path,
        json!({ "mappings": [], "bogus": 1 }),
        Some(&cookie),
    )
    .await;
    assert_eq!(
        response.status,
        StatusCode::BAD_REQUEST,
        "{}",
        response.text
    );

    // Unknown nested field inside a mapping.
    let response = put_json(
        server,
        &path,
        json!({ "mappings": [{ "group_name": "g", "project_id": Uuid::nil(), "role": "owner", "extra": 1 }] }),
        Some(&cookie),
    )
    .await;
    assert_eq!(
        response.status,
        StatusCode::BAD_REQUEST,
        "{}",
        response.text
    );
}

#[tokio::test]
async fn duplicate_mapping_returns_400() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let server = &server;
    let pool = server.pool();
    let _admin = create_user(&server.state, "admin", PASSWORD, true).await;
    let provider = create_provider(pool, "prov-dup", true, None).await;
    let path = provider_path(provider);
    let cookie = sign_in(server, "admin", PASSWORD).await;

    let response = put_json(
        server,
        &path,
        json!({ "mappings": [
            { "group_name": "g", "project_id": Uuid::nil(), "role": "owner" },
            { "group_name": "g", "project_id": Uuid::nil(), "role": "member" },
        ] }),
        Some(&cookie),
    )
    .await;
    assert_eq!(
        response.status,
        StatusCode::BAD_REQUEST,
        "{}",
        response.text
    );
}

#[tokio::test]
async fn invalid_role_returns_400() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let server = &server;
    let pool = server.pool();
    let _admin = create_user(&server.state, "admin", PASSWORD, true).await;
    let provider = create_provider(pool, "prov-role", true, None).await;
    let path = provider_path(provider);
    let cookie = sign_in(server, "admin", PASSWORD).await;

    let response = put_json(
        server,
        &path,
        json!({ "mappings": [{ "group_name": "g", "project_id": Uuid::nil(), "role": "editor" }] }),
        Some(&cookie),
    )
    .await;
    assert_eq!(
        response.status,
        StatusCode::BAD_REQUEST,
        "{}",
        response.text
    );
}

#[tokio::test]
async fn too_many_mappings_returns_400() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let server = &server;
    let pool = server.pool();
    let admin = create_user(&server.state, "admin", PASSWORD, true).await;
    let provider = create_provider(pool, "prov-many", true, None).await;
    let path = provider_path(provider);
    let project = create_project(pool, "p", admin.id).await;
    // admin is already an owner of p via create_project.
    let cookie = sign_in(server, "admin", PASSWORD).await;

    // 1024 is the boundary: allowed.
    let mut mappings = Vec::new();
    for i in 0..1024u32 {
        mappings.push(
            json!({ "group_name": format!("g{i}"), "project_id": project, "role": "viewer" }),
        );
    }
    let response = put_json(
        server,
        &path,
        json!({ "mappings": mappings }),
        Some(&cookie),
    )
    .await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text);

    // 1025 is rejected.
    let mut mappings = Vec::new();
    for i in 0..1025u32 {
        mappings.push(
            json!({ "group_name": format!("g{i}"), "project_id": project, "role": "viewer" }),
        );
    }
    let response = put_json(
        server,
        &path,
        json!({ "mappings": mappings }),
        Some(&cookie),
    )
    .await;
    assert_eq!(
        response.status,
        StatusCode::BAD_REQUEST,
        "{}",
        response.text
    );
}

#[tokio::test]
async fn group_name_byte_boundary() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let server = &server;
    let pool = server.pool();
    let admin = create_user(&server.state, "admin", PASSWORD, true).await;
    let provider = create_provider(pool, "prov-bytes", true, None).await;
    let path = provider_path(provider);
    let project = create_project(pool, "p", admin.id).await;
    // admin is already an owner of p via create_project.
    let cookie = sign_in(server, "admin", PASSWORD).await;

    // 256 UTF-8 bytes: allowed.
    let name_256 = "a".repeat(256);
    let response = put_json(
        server,
        &path,
        json!({ "mappings": [{ "group_name": name_256, "project_id": project, "role": "viewer" }] }),
        Some(&cookie),
    )
    .await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text);

    // 257 UTF-8 bytes: rejected.
    let name_257 = "a".repeat(257);
    let response = put_json(
        server,
        &path,
        json!({ "mappings": [{ "group_name": name_257, "project_id": project, "role": "viewer" }] }),
        Some(&cookie),
    )
    .await;
    assert_eq!(
        response.status,
        StatusCode::BAD_REQUEST,
        "{}",
        response.text
    );

    // Multi-byte: 128 2-byte chars = 256 bytes, allowed.
    let name_2byte = "â".repeat(128);
    let response = put_json(
        server,
        &path,
        json!({ "mappings": [{ "group_name": name_2byte, "project_id": project, "role": "viewer" }] }),
        Some(&cookie),
    )
    .await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text);
}

#[tokio::test]
async fn whitespace_only_group_name_returns_400() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let server = &server;
    let pool = server.pool();
    let admin = create_user(&server.state, "admin", PASSWORD, true).await;
    let provider = create_provider(pool, "prov-ws", true, None).await;
    let path = provider_path(provider);
    let project = create_project(pool, "p", admin.id).await;
    // admin is already an owner of p via create_project.
    let cookie = sign_in(server, "admin", PASSWORD).await;

    let response = put_json(
        server,
        &path,
        json!({ "mappings": [{ "group_name": "   ", "project_id": project, "role": "viewer" }] }),
        Some(&cookie),
    )
    .await;
    assert_eq!(
        response.status,
        StatusCode::BAD_REQUEST,
        "{}",
        response.text
    );
}

#[tokio::test]
async fn control_character_group_name_returns_400() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let server = &server;
    let pool = server.pool();
    let admin = create_user(&server.state, "admin", PASSWORD, true).await;
    let provider = create_provider(pool, "prov-ctrl", true, None).await;
    let path = provider_path(provider);
    let project = create_project(pool, "p", admin.id).await;
    // admin is already an owner of p via create_project.
    let cookie = sign_in(server, "admin", PASSWORD).await;

    let response = put_json(
        server,
        &path,
        json!({ "mappings": [{ "group_name": "g\u{0001}", "project_id": project, "role": "viewer" }] }),
        Some(&cookie),
    )
    .await;
    assert_eq!(
        response.status,
        StatusCode::BAD_REQUEST,
        "{}",
        response.text
    );
}
