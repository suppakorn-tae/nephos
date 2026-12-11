//! Tests for gateway placement and host config versions (gateways.rs).

use super::*;
use crate::{Database, TestDatabase};
use sqlx::PgPool;

pub(super) async fn db() -> Option<(TestDatabase, Database)> {
    let test = TestDatabase::new()
        .await
        .inspect_err(|e| eprintln!("no test Postgres: {e}"))
        .ok()?;
    let db = Database::connect(test.url()).await.expect("connect");
    Some((test, db))
}

/// A healthy host with a default storage class on `local-lvm`.
pub(super) async fn healthy_host(pool: &PgPool, name: &str, node: &str) -> Uuid {
    let host = sqlx::query_scalar(
        "INSERT INTO hosts (name, pve_node, cpu_threads, memory_mib, agent_cert_fingerprint, agent_seen_at)
         VALUES ($1, $2, 16, 32768, $2, now()) RETURNING id",
    )
    .bind(name)
    .bind(node)
    .fetch_one(pool)
    .await
    .unwrap();
    sqlx::query(
        "WITH class AS (
             INSERT INTO storage_classes (name, is_default) VALUES ('standard', true)
             ON CONFLICT (name) DO UPDATE SET is_default = true RETURNING id
         )
         INSERT INTO host_storages (host_id, pve_storage, storage_class_id)
         SELECT $1, 'local-lvm', id FROM class",
    )
    .bind(host)
    .execute(pool)
    .await
    .unwrap();
    host
}

pub(super) async fn subnet_with_gateway(pool: &PgPool, host_id: Uuid) -> Uuid {
    sqlx::query_scalar(
        "WITH project AS (INSERT INTO projects (name) VALUES ('test') RETURNING id),
             vpc_resource AS (
                 INSERT INTO resources (project_id, kind, name)
                 SELECT id, 'vpc', 'test-vpc' FROM project RETURNING id, project_id
             ), vpc AS (
                 INSERT INTO vpcs (id, vrf_vni, sdn_zone) SELECT id, 6000, 'testvpc' FROM vpc_resource
             ), children AS (
                 INSERT INTO resources (project_id, kind, name, parent_id)
                 SELECT project_id, kind, name, id FROM vpc_resource
                 CROSS JOIN (VALUES ('gateway', 'test-gateway'), ('subnet', 'test-subnet')) child(kind, name)
                 RETURNING id, parent_id, kind
             ), gateway AS (
                 INSERT INTO vpc_gateways (id, vpc_id, host_id)
                 SELECT id, parent_id, $1 FROM children WHERE kind = 'gateway'
             )
             INSERT INTO subnets (id, vpc_id, cidr, vni, vnet_id)
             SELECT id, parent_id, '10.10.40.0/24', 6001, 'testnet' FROM children
             WHERE kind = 'subnet' RETURNING id",
    )
    .bind(host_id)
    .fetch_one(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn pick_host_skips_maintenance_unseen_and_unenrolled_hosts() {
    let Some((_test, db)) = db().await else {
        return;
    };
    let pool = db.pool();
    sqlx::query(
        "INSERT INTO hosts (name, pve_node, cpu_threads, memory_mib, maintenance,
                            agent_cert_fingerprint, agent_seen_at)
         VALUES ('a', 'node-a', 16, 32768, true, 'a', now()),
                ('b', 'node-b', 16, 32768, false, 'b', NULL),
                ('c', 'node-c', 16, 32768, false, NULL, now())",
    )
    .execute(pool)
    .await
    .unwrap();
    assert_eq!(pick_host(pool, 128, 0).await.unwrap(), None);
}

#[tokio::test]
async fn pick_host_prefers_the_host_with_fewest_gateways() {
    let Some((_test, db)) = db().await else {
        return;
    };
    let pool = db.pool();
    let second = healthy_host(pool, "b", "node-1").await;
    let first = healthy_host(pool, "a", "node-2").await;
    let picked = pick_host(pool, 128, 0).await.unwrap();
    assert_eq!(picked, Some((first, String::from("node-2"))));
    subnet_with_gateway(pool, first).await;
    assert_eq!(pick_host(pool, 128, 0).await.unwrap().unwrap().0, second);
}

#[tokio::test]
async fn pick_host_skips_a_host_without_a_default_storage() {
    let Some((_test, db)) = db().await else {
        return;
    };
    let pool = db.pool();
    let first = healthy_host(pool, "a", "node-1").await;
    let second = healthy_host(pool, "b", "node-2").await;
    // Both hosts have no gateway, so "a" wins by name; drop its storage.
    sqlx::query("DELETE FROM host_storages WHERE host_id = $1")
        .bind(first)
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(pick_host(pool, 128, 0).await.unwrap().unwrap().0, second);
    sqlx::query("DELETE FROM host_storages WHERE host_id = $1")
        .bind(second)
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(pick_host(pool, 128, 0).await.unwrap(), None);
}

#[tokio::test]
async fn pick_host_skips_a_host_put_in_maintenance_concurrently() {
    let Some((_test, db)) = db().await else {
        return;
    };
    let pool = db.pool();
    let first = healthy_host(pool, "a", "node-1").await;
    let second = healthy_host(pool, "b", "node-2").await;
    let mut patch = pool.begin().await.unwrap();
    let blocker: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *patch)
        .await
        .unwrap();
    sqlx::query("UPDATE hosts SET maintenance = true WHERE id = $1")
        .bind(first)
        .execute(&mut *patch)
        .await
        .unwrap();

    let mut placement = pool.begin().await.unwrap();
    let pick = pick_host(&mut *placement, 128, 0);
    tokio::pin!(pick);
    let wait_for_lock = async {
        loop {
            let blocked: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                 WHERE datname = current_database() AND $1 = ANY(pg_blocking_pids(pid)))",
            )
            .bind(blocker)
            .fetch_one(pool)
            .await
            .unwrap();
            if blocked {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    let timeout = Duration::from_secs(5);
    tokio::select! {
        picked = &mut pick => panic!("placement finished before maintenance committed: {picked:?}"),
        blocked = tokio::time::timeout(timeout, wait_for_lock) => blocked.expect("pick waits on the host lock"),
    }
    patch.commit().await.unwrap();
    assert_eq!(
        tokio::time::timeout(timeout, pick).await.unwrap().unwrap(),
        Some((second, "node-2".into()))
    );
}

#[tokio::test]
async fn host_is_alive_ignores_maintenance() {
    let Some((_test, db)) = db().await else {
        return;
    };
    let pool = db.pool();
    let host = healthy_host(pool, "host", "node-1").await;
    sqlx::query("UPDATE hosts SET maintenance = true WHERE id = $1")
        .bind(host)
        .execute(pool)
        .await
        .unwrap();
    assert!(host_is_alive(pool, host).await.unwrap());
    assert!(!host_is_healthy(pool, host).await.unwrap());

    sqlx::query("UPDATE hosts SET agent_seen_at = now() - interval '5 minutes' WHERE id = $1")
        .bind(host)
        .execute(pool)
        .await
        .unwrap();
    assert!(!host_is_alive(pool, host).await.unwrap());
}

#[tokio::test]
async fn host_is_healthy_turns_false_after_five_minutes_unseen() {
    let Some((_test, db)) = db().await else {
        return;
    };
    let pool = db.pool();
    let host = healthy_host(pool, "host", "node-1").await;
    let mut tx = pool.begin().await.unwrap();
    assert!(host_is_healthy(&mut *tx, host).await.unwrap());
    sqlx::query("UPDATE hosts SET agent_seen_at = now() - interval '5 minutes' WHERE id = $1")
        .bind(host)
        .execute(&mut *tx)
        .await
        .unwrap();
    assert!(!host_is_healthy(&mut *tx, host).await.unwrap());
}

#[tokio::test]
async fn default_storage_finds_the_default_class_storage() {
    let Some((_test, db)) = db().await else {
        return;
    };
    let pool = db.pool();
    let host = healthy_host(pool, "a", "node-1").await;
    // healthy_host mapped the default class already; start from no storage.
    sqlx::query("UPDATE storage_classes SET is_default = false WHERE is_default")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM host_storages WHERE host_id = $1")
        .bind(host)
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(default_storage(pool, host).await.unwrap(), None);
    sqlx::query(
        "WITH classes AS (INSERT INTO storage_classes (name, is_default)
             VALUES ('fast', true), ('bulk', false) RETURNING id, is_default)
         INSERT INTO host_storages (host_id, pve_storage, storage_class_id)
         SELECT $1, CASE WHEN is_default THEN 'local-lvm' ELSE 'local' END, id FROM classes",
    )
    .bind(host)
    .execute(pool)
    .await
    .unwrap();
    let storage = default_storage(pool, host).await.unwrap();
    assert_eq!(storage.as_deref(), Some("local-lvm"));
}

#[tokio::test]
async fn bump_for_subnet_bumps_only_the_gateway_host() {
    let Some((_test, db)) = db().await else {
        return;
    };
    let pool = db.pool();
    let host = healthy_host(pool, "a", "node-1").await;
    let other = healthy_host(pool, "b", "node-2").await;
    let subnet = subnet_with_gateway(pool, host).await;
    bump_host_config(pool, host).await.unwrap();
    bump_for_subnet(pool, subnet).await.unwrap();
    sqlx::query("UPDATE vpc_gateways SET host_id = NULL")
        .execute(pool)
        .await
        .unwrap();
    bump_for_subnet(pool, subnet).await.unwrap();
    let versions: Vec<(Uuid, i64)> =
        sqlx::query_as("SELECT id, config_version FROM hosts ORDER BY name")
            .fetch_all(pool)
            .await
            .unwrap();
    assert_eq!(versions, [(host, 2), (other, 0)]);
}
