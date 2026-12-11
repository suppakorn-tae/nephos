//! Error response tests: 404, 413, 415, 500 for group-mappings routes.

use super::oidc_group_mappings_tests::*;
use axum::http::StatusCode;
use serde_json::json;
use uuid::Uuid;

#[tokio::test]
async fn put_unknown_provider_returns_404() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let server = &server;
    create_user(&server.state, "admin", PASSWORD, true).await;
    let cookie = sign_in(server, "admin", PASSWORD).await;
    let path = provider_path(Uuid::nil());
    let response = put_json(server, &path, json!({ "mappings": [] }), Some(&cookie)).await;
    assert_eq!(response.status, StatusCode::NOT_FOUND, "{}", response.text);
}

#[tokio::test]
async fn put_missing_project_returns_404() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let server = &server;
    let pool = server.pool();
    let _admin = create_user(&server.state, "admin", PASSWORD, true).await;
    let provider = create_provider(pool, "prov-mp", true, None).await;
    let path = provider_path(provider);
    let cookie = sign_in(server, "admin", PASSWORD).await;

    let response = put_json(
        server,
        &path,
        json!({ "mappings": [{ "group_name": "g", "project_id": Uuid::nil(), "role": "viewer" }] }),
        Some(&cookie),
    )
    .await;
    assert_eq!(response.status, StatusCode::NOT_FOUND, "{}", response.text);
}

#[tokio::test]
async fn put_deleting_project_returns_404() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let server = &server;
    let pool = server.pool();
    let admin = create_user(&server.state, "admin", PASSWORD, true).await;
    let provider = create_provider(pool, "prov-del", true, None).await;
    let path = provider_path(provider);
    let project = create_project(pool, "deleting", admin.id).await;
    // admin is already an owner of the project via create_project.
    // Mark the project as deleting.
    nephos_store::projects::delete_project(pool, project)
        .await
        .expect("mark deleting");
    let cookie = sign_in(server, "admin", PASSWORD).await;

    let response = put_json(
        server,
        &path,
        json!({ "mappings": [{ "group_name": "g", "project_id": project, "role": "viewer" }] }),
        Some(&cookie),
    )
    .await;
    assert_eq!(response.status, StatusCode::NOT_FOUND, "{}", response.text);
}

#[tokio::test]
async fn oversized_body_returns_413() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let server = &server;
    let pool = server.pool();
    let _admin = create_user(&server.state, "admin", PASSWORD, true).await;
    let provider = create_provider(pool, "prov-413", true, None).await;
    let path = provider_path(provider);
    let cookie = sign_in(server, "admin", PASSWORD).await;

    // Body larger than 1 MiB.
    let big = vec![b'x'; 1024 * 1024 + 1];
    let response = put_raw(server, &path, big, "application/json", Some(&cookie)).await;
    assert_eq!(
        response.status,
        StatusCode::PAYLOAD_TOO_LARGE,
        "{}",
        response.text
    );
}

#[tokio::test]
async fn unsupported_content_type_returns_415() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let server = &server;
    let pool = server.pool();
    let _admin = create_user(&server.state, "admin", PASSWORD, true).await;
    let provider = create_provider(pool, "prov-415", true, None).await;
    let path = provider_path(provider);
    let cookie = sign_in(server, "admin", PASSWORD).await;

    let response = put_raw(server, &path, b"{}".to_vec(), "text/plain", Some(&cookie)).await;
    assert_eq!(
        response.status,
        StatusCode::UNSUPPORTED_MEDIA_TYPE,
        "{}",
        response.text
    );
}

#[tokio::test]
async fn audit_failure_returns_500_and_leaves_prior_set() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let server = &server;
    let pool = server.pool();
    let admin = create_user(&server.state, "admin", PASSWORD, true).await;
    let provider = create_provider(pool, "prov-500", true, None).await;
    let path = provider_path(provider);
    let alpha = create_project(pool, "alpha", admin.id).await;
    let beta = create_project(pool, "beta", admin.id).await;
    // admin is already an owner of alpha and beta via create_project.

    let cookie = sign_in(server, "admin", PASSWORD).await;
    // Seed one mapping (audit works).
    let good = json!({ "mappings": [{ "group_name": "g", "project_id": alpha, "role": "owner" }] });
    let response = put_json(server, &path, good.clone(), Some(&cookie)).await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text);

    // Break audit: reject the replace action.
    sqlx::query(
        "alter table audit_log add constraint reject_replace_mapping \
         check (action <> 'oidc.group_mappings.replace') not valid",
    )
    .execute(pool)
    .await
    .expect("add constraint");

    // Changing the set now fails with 500.
    let changed =
        json!({ "mappings": [{ "group_name": "g", "project_id": beta, "role": "member" }] });
    let response = put_json(server, &path, changed, Some(&cookie)).await;
    assert_eq!(
        response.status,
        StatusCode::INTERNAL_SERVER_ERROR,
        "{}",
        response.text
    );

    // The prior set is intact.
    let response = get_json(server, &path, Some(&cookie)).await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text);
    let mappings = mappings_of(&response.json());
    assert_eq!(mappings.len(), 1);
    assert_eq!(
        mappings[0]["project_id"].as_str().map(|s| s.to_owned()),
        Some(alpha.to_string())
    );

    // Restore audit.
    sqlx::query("alter table audit_log drop constraint reject_replace_mapping")
        .execute(pool)
        .await
        .expect("drop constraint");
}
