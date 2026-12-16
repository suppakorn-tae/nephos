//! Tests for authenticated agent downloads and per-host release selection.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use futures::StreamExt as _;
use nephos_store::updates::{Release, create_run, insert_release, update_run};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use sqlx::PgPool;
use tempfile::TempDir;
use time::OffsetDateTime;
use tower::ServiceExt as _;
use uuid::Uuid;

use super::test_support::Server;
use super::{CONFIG_PATH, RELEASE_PATH};

pub(super) const BINARY: &[u8] = b"\x7fELF\x00\xffagent binary";

pub(super) fn release_path(version: &str) -> String {
    RELEASE_PATH.replace("{version}", version)
}

pub(super) async fn add_release(
    pool: &PgPool,
    cache: &TempDir,
    version: &str,
    verified: bool,
) -> Release {
    add_release_with_binary(pool, cache, version, verified, BINARY).await
}

async fn add_release_with_binary(
    pool: &PgPool,
    cache: &TempDir,
    version: &str,
    verified: bool,
    binary: &[u8],
) -> Release {
    let path = cache.path().join(version);
    tokio::fs::write(&path, binary).await.unwrap();
    let now = OffsetDateTime::now_utc();
    let release = Release {
        version: version.into(),
        notes: String::new(),
        published_at: now,
        agent_sha256: hex::encode(Sha256::digest(binary)),
        agent_minisig: "stored signature".into(),
        agent_path: path.to_str().unwrap().to_owned(),
        verified_at: verified.then_some(now),
    };
    insert_release(pool, &release).await.unwrap();
    release
}

#[tokio::test]
async fn download_without_verified_enrolled_identity_is_unauthorized() {
    let server = Server::start(false).await.expect("test postgres");
    let cache = tempfile::tempdir().unwrap();
    add_release(&server.pool, &cache, "1.10.0", true).await;
    for fingerprint in [None, Some(""), Some("unknown-fingerprint")] {
        let (status, _) = server
            .call(
                Method::GET,
                &release_path("1.10.0"),
                fingerprint,
                None,
                None,
            )
            .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{fingerprint:?}");
    }
}

#[tokio::test]
async fn download_rejects_malformed_versions() {
    let server = Server::start(false).await.expect("test postgres");
    let cache = tempfile::tempdir().unwrap();
    add_release(&server.pool, &cache, "not-a-version", true).await;
    let host = server.add_host("node-1").await;
    set_host_version(&server.pool, host, "node-1", None).await;

    for version in ["1.10.0%00", "%FF", "not-a-version"] {
        let (status, _) = server
            .call(
                Method::GET,
                &release_path(version),
                Some("node-1"),
                None,
                None,
            )
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{version}");
    }
}

#[tokio::test]
async fn download_holds_its_buffer_slot_until_the_last_bytes_are_released() {
    let server = Server::start(false).await.expect("test postgres");
    let cache = tempfile::tempdir().unwrap();
    let mut binary = vec![0xa5; 64 * 1024 + 1];
    let release = add_release_with_binary(&server.pool, &cache, "1.10.0", true, &binary).await;
    let host = server.add_host("node-1").await;
    set_host_version(&server.pool, host, "node-1", None).await;
    let download = || {
        server.app.clone().oneshot(
            Request::get(release_path("1.10.0"))
                .header("x-test-fingerprint", "node-1")
                .body(Body::empty())
                .unwrap(),
        )
    };

    let response = download().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        download().await.unwrap().status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    let (parts, body) = response.into_parts();
    let mut body = body.into_data_stream();
    let mut last_chunk = body.next().await.unwrap().unwrap();
    let mut received = last_chunk.to_vec();
    while let Some(chunk) = body.next().await {
        last_chunk = chunk.unwrap();
        received.extend_from_slice(&last_chunk);
    }
    assert_eq!(received.len(), binary.len(), "incomplete release body");
    assert!(
        received == binary,
        "release body differs from cached binary"
    );
    assert_eq!(
        parts.headers["x-agent-sha256"],
        hex::encode(Sha256::digest(&received))
    );
    drop(body);
    assert_eq!(
        download().await.unwrap().status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    drop(last_chunk);
    assert_eq!(download().await.unwrap().status(), StatusCode::OK);

    // Corrupt a byte past the first frame while preserving the length and stored digest.
    *binary.last_mut().unwrap() ^= 1;
    tokio::fs::write(&release.agent_path, &binary)
        .await
        .unwrap();
    assert_eq!(
        download().await.unwrap().status(),
        StatusCode::INTERNAL_SERVER_ERROR,
        "same-length tampered release was not rejected"
    );
}

async fn set_host_version(pool: &PgPool, id: Uuid, name: &str, version: Option<&str>) {
    sqlx::query("update hosts set agent_cert_fingerprint = $2, agent_version = $3 where id = $1")
        .bind(id)
        .bind(name)
        .bind(version)
        .execute(pool)
        .await
        .unwrap();
}

async fn add_admin(pool: &PgPool) -> Uuid {
    sqlx::query_scalar(
        "insert into users (username, first_name, last_name) values ('admin', 'A', 'B') returning id",
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn config_release(server: &Server, fingerprint: &str) -> Option<Value> {
    let (status, config) = server
        .call(Method::GET, CONFIG_PATH, Some(fingerprint), None, None)
        .await;
    assert_eq!(status, StatusCode::OK, "{config}");
    config.get("agent_release").cloned()
}

#[tokio::test]
async fn config_omits_release_when_another_run_is_in_preflight() {
    let server = Server::start(false).await.expect("test postgres");
    let cache = tempfile::tempdir().unwrap();
    add_release(&server.pool, &cache, "1.10.0", true).await;
    add_release(&server.pool, &cache, "2.0.0", true).await;
    let host = server.add_host("node-1").await;
    set_host_version(&server.pool, host, "node-1", Some("1.9.0")).await;
    let admin = add_admin(&server.pool).await;
    create_run(
        &server.pool,
        "1.10.0",
        admin,
        "agents",
        &json!({"agent_host_id": host}),
    )
    .await
    .unwrap();
    assert!(config_release(&server, "node-1").await.is_some());

    create_run(&server.pool, "2.0.0", admin, "preflight", &json!({}))
        .await
        .unwrap();
    assert_eq!(config_release(&server, "node-1").await, None);
}

#[tokio::test]
async fn config_omits_release_with_only_new_build_metadata() {
    let server = Server::start(false).await.expect("test postgres");
    let cache = tempfile::tempdir().unwrap();
    add_release(&server.pool, &cache, "1.10.0+build", true).await;
    let host = server.add_host("node-1").await;
    set_host_version(&server.pool, host, "node-1", Some("1.9.0")).await;
    let admin = add_admin(&server.pool).await;
    create_run(
        &server.pool,
        "1.10.0+build",
        admin,
        "agents",
        &json!({"agent_host_id": host}),
    )
    .await
    .unwrap();
    assert!(config_release(&server, "node-1").await.is_some());

    set_host_version(&server.pool, host, "node-1", Some("1.10.0")).await;
    assert_eq!(config_release(&server, "node-1").await, None);
}

#[tokio::test]
async fn config_advertises_only_the_verified_newer_release_from_its_active_run() {
    let server = Server::start(false).await.expect("test postgres");
    let cache = tempfile::tempdir().unwrap();
    let release = add_release(&server.pool, &cache, "1.10.0", true).await;
    add_release(&server.pool, &cache, "2.0.0", true).await;
    let host = server.add_host("node-1").await;
    let other_host = server.add_host("node-2").await;
    set_host_version(&server.pool, host, "node-1", Some("1.9.0")).await;
    set_host_version(&server.pool, other_host, "node-2", Some("1.9.0")).await;
    assert_eq!(config_release(&server, "node-1").await, None);

    let admin = add_admin(&server.pool).await;
    let target = json!({"agent_host_id": host});
    let run = create_run(&server.pool, &release.version, admin, "preflight", &target)
        .await
        .unwrap();
    for (state, steps, finished_at) in [
        ("preflight", target.clone(), None),
        ("agents", json!([]), None),
        ("agents", json!({"agent_host_id": [host]}), None),
        ("failed", target.clone(), None),
        ("agents", target.clone(), Some(OffsetDateTime::now_utc())),
    ] {
        update_run(&server.pool, run.id, state, &steps, finished_at)
            .await
            .unwrap();
        assert_eq!(
            config_release(&server, "node-1").await,
            None,
            "{state} {steps}"
        );
    }
    // A finished run is never changed, so reopen it by hand.
    sqlx::query("UPDATE update_runs SET finished_at = NULL WHERE id = $1")
        .bind(run.id)
        .execute(&server.pool)
        .await
        .unwrap();
    update_run(&server.pool, run.id, "agents", &target, None)
        .await
        .unwrap();

    assert_eq!(config_release(&server, "node-2").await, None);
    assert_eq!(
        config_release(&server, "node-1").await,
        Some(json!({
            "version": release.version,
            "sha256": release.agent_sha256,
            "minisig": release.agent_minisig,
        }))
    );
    for version in [Some("1.10.0+other"), Some("1.11.0"), Some("unknown"), None] {
        set_host_version(&server.pool, host, "node-1", version).await;
        assert_eq!(config_release(&server, "node-1").await, None, "{version:?}");
    }
    set_host_version(&server.pool, host, "node-1", Some("1.9.0")).await;
    let competing = create_run(
        &server.pool,
        "2.0.0",
        admin,
        "agents",
        &json!({"agent_host_id": other_host}),
    )
    .await
    .unwrap();
    assert_eq!(config_release(&server, "node-1").await, None);
    assert_eq!(config_release(&server, "node-2").await, None);
    update_run(
        &server.pool,
        competing.id,
        "failed",
        &json!({}),
        Some(OffsetDateTime::now_utc()),
    )
    .await
    .unwrap();
    assert!(config_release(&server, "node-1").await.is_some());

    sqlx::query("update releases set verified_at = null where version = $1")
        .bind(&release.version)
        .execute(&server.pool)
        .await
        .unwrap();
    assert_eq!(config_release(&server, "node-1").await, None);
}
