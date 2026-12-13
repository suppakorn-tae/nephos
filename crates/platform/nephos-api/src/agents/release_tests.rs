//! Tests for authenticated agent downloads and per-host release selection.

use axum::http::{Method, StatusCode};
use nephos_store::updates::{Release, create_run, insert_release, update_run};
use serde_json::{Value, json};
use sqlx::PgPool;
use tempfile::TempDir;
use time::OffsetDateTime;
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
    let path = cache.path().join(version);
    tokio::fs::write(&path, BINARY).await.unwrap();
    let now = OffsetDateTime::now_utc();
    let release = Release {
        version: version.into(),
        notes: String::new(),
        published_at: now,
        agent_sha256: "197d6ea1e1929e69542a7fca222a416c982f4100dcd156dbe057227b1692356d".into(),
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

async fn set_host_version(pool: &PgPool, id: Uuid, name: &str, version: Option<&str>) {
    sqlx::query("update hosts set agent_cert_fingerprint = $2, agent_version = $3 where id = $1")
        .bind(id)
        .bind(name)
        .bind(version)
        .execute(pool)
        .await
        .unwrap();
}

async fn config_release(server: &Server, fingerprint: &str) -> Option<Value> {
    let (status, config) = server
        .call(Method::GET, CONFIG_PATH, Some(fingerprint), None, None)
        .await;
    assert_eq!(status, StatusCode::OK, "{config}");
    config.get("agent_release").cloned()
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

    let admin: Uuid = sqlx::query_scalar(
        "insert into users (username, first_name, last_name) values ('admin', 'A', 'B') returning id",
    )
    .fetch_one(&server.pool)
    .await
    .unwrap();
    let target = json!({"agent_host_id": host});
    let run = create_run(&server.pool, &release.version, admin, "preflight", &target)
        .await
        .unwrap();
    for (state, steps, finished_at) in [
        ("preflight", target.clone(), None),
        ("agents", json!([]), None),
        ("agents", json!({"agent_host_id": [host]}), None),
        ("agents", target.clone(), Some(OffsetDateTime::now_utc())),
        ("failed", target.clone(), None),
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
    update_run(&server.pool, competing.id, "failed", &json!({}), None)
        .await
        .unwrap();

    sqlx::query("update releases set verified_at = null where version = $1")
        .bind(&release.version)
        .execute(&server.pool)
        .await
        .unwrap();
    assert_eq!(config_release(&server, "node-1").await, None);
}
