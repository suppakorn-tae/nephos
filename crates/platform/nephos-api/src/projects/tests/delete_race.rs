//! Project edits wait for an in-progress deletion before returning a conflict.

use std::time::Duration;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use serde_json::json;
use uuid::Uuid;

use super::{
    TestServer, create_project, create_user, post_json, request, signed_in, wait_for_project_lock,
};

#[tokio::test]
async fn rename_waits_for_project_delete_then_409() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (_, token) = signed_in(&server, "owner", false).await;
    let project = create_project(&server, &token).await;
    let write = request(
        Method::PATCH,
        &format!("/api/projects/{project}"),
        Some(&json!({ "name": "renamed" })),
        Some(&token),
    );

    assert_write_waits_then_conflicts(&server, project, write).await;
}

#[tokio::test]
async fn add_member_waits_for_project_delete_then_409() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (_, token) = signed_in(&server, "owner", false).await;
    let project = create_project(&server, &token).await;
    let target = create_user(&server.state, "target", false).await;
    let write = request(
        Method::POST,
        &format!("/api/projects/{project}/members/{}", target.id),
        Some(&json!({ "role": "member" })),
        Some(&token),
    );

    assert_write_waits_then_conflicts(&server, project, write).await;
}

#[tokio::test]
async fn change_member_role_waits_for_project_delete_then_409() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (_, token) = signed_in(&server, "owner", false).await;
    let project = create_project(&server, &token).await;
    let path = add_target_member(&server, project, &token).await;
    let write = request(
        Method::PATCH,
        &path,
        Some(&json!({ "role": "viewer" })),
        Some(&token),
    );

    assert_write_waits_then_conflicts(&server, project, write).await;
}

#[tokio::test]
async fn remove_member_waits_for_project_delete_then_409() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (_, token) = signed_in(&server, "owner", false).await;
    let project = create_project(&server, &token).await;
    let path = add_target_member(&server, project, &token).await;
    let write = request(Method::DELETE, &path, None, Some(&token));

    assert_write_waits_then_conflicts(&server, project, write).await;
}

async fn add_target_member(server: &TestServer, project: Uuid, token: &str) -> String {
    let target = create_user(&server.state, "target", false).await;
    let path = format!("/api/projects/{project}/members/{}", target.id);
    let added = post_json(server, &path, json!({ "role": "member" }), Some(token)).await;
    assert_eq!(added.status, StatusCode::CREATED, "{}", added.text);
    path
}

async fn assert_write_waits_then_conflicts(
    server: &TestServer,
    project: Uuid,
    write: Request<Body>,
) {
    let pool = server.pool();
    let mut teardown = pool.begin().await.expect("teardown transaction");
    let teardown_pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *teardown)
        .await
        .expect("teardown connection");
    sqlx::query("update projects set deleting_at = now() where id = $1")
        .bind(project)
        .execute(&mut *teardown)
        .await
        .expect("mark project deleting");

    let write = server.send(write);
    tokio::pin!(write);
    let timeout = Duration::from_secs(5);
    tokio::select! {
        response = &mut write => panic!("project write finished before deletion committed: {}", response.status),
        observed = tokio::time::timeout(timeout, wait_for_project_lock(pool, teardown_pid)) => {
            observed.expect("write waits on project lock");
        }
    }
    teardown.commit().await.expect("commit project deletion");
    let response = tokio::time::timeout(timeout, write)
        .await
        .expect("project write completes");
    assert_eq!(response.status, StatusCode::CONFLICT, "{}", response.text);
    assert_eq!(response.json()["error"], "the project is being deleted");
}
