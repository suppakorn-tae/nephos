//! VPC gateway placement and host config versions (NET-11).

use std::time::Duration;

use sqlx::PgExecutor;
use uuid::Uuid;

use crate::Result;
use crate::hosts::DEFAULT_MEMORY_HEADROOM_MIB;

/// Maximum age of the last heartbeat for a gateway host.
pub const HEALTHY_WITHIN: Duration = Duration::from_secs(300);

/// Selects an enrolled host with a recent heartbeat, enough free memory, and maintenance disabled.
/// Prefers the fewest gateways, then the first host by name. Returns its ID
/// and Proxmox node name, or `None` when no host qualifies.
pub async fn pick_host(
    db: impl PgExecutor<'_>,
    need_memory_mib: u32,
) -> Result<Option<(Uuid, String)>> {
    Ok(sqlx::query_as(
        "SELECT h.id, h.pve_node FROM hosts h
         WHERE NOT h.maintenance AND h.agent_cert_fingerprint IS NOT NULL
           AND h.agent_seen_at > now() - make_interval(secs => $1)
           AND coalesce(h.memory_limit_mib, greatest(h.memory_mib - $3, 0))
               - COALESCE((SELECT sum(memory_mib) FROM virtual_machines WHERE host_id = h.id), 0)
               - COALESCE((SELECT sum(memory_mib) FROM vpc_gateways WHERE host_id = h.id), 0) >= $2
         ORDER BY (SELECT count(*) FROM vpc_gateways g WHERE g.host_id = h.id), h.name
         LIMIT 1",
    )
    .bind(HEALTHY_WITHIN.as_secs_f64())
    .bind(i64::from(need_memory_mib))
    .bind(DEFAULT_MEMORY_HEADROOM_MIB)
    .fetch_optional(db)
    .await?)
}

/// Checks whether this host still qualifies for gateway placement.
pub async fn host_is_healthy(db: impl PgExecutor<'_>, host_id: Uuid) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1 FROM hosts
             WHERE id = $1 AND NOT maintenance AND agent_cert_fingerprint IS NOT NULL
               AND agent_seen_at > now() - make_interval(secs => $2)
         )",
    )
    .bind(host_id)
    .bind(HEALTHY_WITHIN.as_secs_f64())
    .fetch_one(db)
    .await?)
}

/// Returns the Proxmox storage mapped to the default class on the given host.
/// If several storages use that class, returns the first by storage name.
pub async fn default_storage(db: impl PgExecutor<'_>, host_id: Uuid) -> Result<Option<String>> {
    Ok(sqlx::query_scalar(
        "SELECT hs.pve_storage FROM host_storages hs
         JOIN storage_classes sc ON sc.id = hs.storage_class_id
         WHERE hs.host_id = $1 AND sc.is_default
         ORDER BY hs.pve_storage
         LIMIT 1",
    )
    .bind(host_id)
    .fetch_optional(db)
    .await?)
}

/// Increments the desired config version so the host's agent pulls new config.
pub async fn bump_host_config(db: impl PgExecutor<'_>, host_id: Uuid) -> Result<()> {
    sqlx::query("UPDATE hosts SET config_version = config_version + 1 WHERE id = $1")
        .bind(host_id)
        .execute(db)
        .await?;
    Ok(())
}

/// Increments the config version of the host running this subnet's VPC gateway.
/// Does nothing until the gateway is placed.
pub async fn bump_for_subnet(db: impl PgExecutor<'_>, subnet_id: Uuid) -> Result<()> {
    sqlx::query(
        "UPDATE hosts h SET config_version = h.config_version + 1
         FROM subnets s JOIN vpc_gateways g ON g.vpc_id = s.vpc_id
         WHERE s.id = $1 AND h.id = g.host_id",
    )
    .bind(subnet_id)
    .execute(db)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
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

    pub(super) async fn healthy_host(pool: &PgPool, name: &str, node: &str) -> Uuid {
        sqlx::query_scalar(
            "INSERT INTO hosts (name, pve_node, cpu_threads, memory_mib, agent_cert_fingerprint, agent_seen_at)
             VALUES ($1, $2, 16, 32768, $2, now()) RETURNING id",
        )
        .bind(name)
        .bind(node)
        .fetch_one(pool)
        .await
        .unwrap()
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
        assert_eq!(pick_host(pool, 128).await.unwrap(), None);
    }

    #[tokio::test]
    async fn pick_host_prefers_the_host_with_fewest_gateways() {
        let Some((_test, db)) = db().await else {
            return;
        };
        let pool = db.pool();
        let second = healthy_host(pool, "b", "node-1").await;
        let first = healthy_host(pool, "a", "node-2").await;
        let picked = pick_host(pool, 128).await.unwrap();
        assert_eq!(picked, Some((first, String::from("node-2"))));
        subnet_with_gateway(pool, first).await;
        assert_eq!(pick_host(pool, 128).await.unwrap().unwrap().0, second);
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
}

#[cfg(test)]
mod capacity_tests {
    use super::tests::{db, healthy_host, subnet_with_gateway};
    use super::*;
    use crate::hosts::{candidates, set_memory_limit_mib};
    use sqlx::PgPool;

    async fn another_gateway(pool: &PgPool, host: Option<Uuid>, memory_mib: Option<i32>) {
        sqlx::query(
            "WITH project AS (
                 INSERT INTO projects (name) VALUES ('another') RETURNING id
             ), vpc_resource AS (
                 INSERT INTO resources (project_id, kind, name)
                 SELECT id, 'vpc', 'another' FROM project RETURNING id, project_id
             ), vpc AS (
                 INSERT INTO vpcs (id, vrf_vni, sdn_zone)
                 SELECT id, 6002, 'another' FROM vpc_resource
             ), gateway_resource AS (
                 INSERT INTO resources (project_id, kind, name, parent_id)
                 SELECT project_id, 'gateway', 'gateway', id FROM vpc_resource
                 RETURNING id, parent_id
             )
             INSERT INTO vpc_gateways (id, vpc_id, host_id, memory_mib)
             SELECT id, parent_id, $1, $2 FROM gateway_resource",
        )
        .bind(host)
        .bind(memory_mib)
        .execute(pool)
        .await
        .expect("insert another gateway");
    }

    async fn vm_on_host(pool: &PgPool, host: Uuid, subnet: Uuid) {
        sqlx::query(
            "WITH vm_resource AS (
                 INSERT INTO resources (project_id, kind, name)
                 SELECT project_id, 'vm', 'test-vm' FROM resources WHERE id = $2
                 RETURNING id
             ), release AS (
                 INSERT INTO image_releases (distro, release, display_name)
                 VALUES ('ubuntu', '24.04', 'Ubuntu') RETURNING id
             ), build AS (
                 INSERT INTO image_builds (release_id, serial, reason)
                 SELECT id, '1', 'new_release' FROM release RETURNING id
             ), class AS (
                 INSERT INTO storage_classes (name) VALUES ('capacity-test') RETURNING id
             ), vmid AS (
                 INSERT INTO vmids (vmid, purpose) VALUES (10000, 'vm') RETURNING vmid
             )
             INSERT INTO virtual_machines (id, vmid, subnet_id, host_id, image_build_id,
                 vcpu, memory_mib, boot_disk_gib, boot_storage_class_id, mac_address, login_user)
             SELECT vm_resource.id, vmid.vmid, $2, $1, build.id,
                    2, 1024, 10, class.id, 'aa:bb:cc:dd:ee:ff', 'ubuntu'
             FROM vm_resource, vmid, build, class",
        )
        .bind(host)
        .bind(subnet)
        .execute(pool)
        .await
        .expect("insert VM");
    }

    #[tokio::test]
    async fn candidates_count_gateway_memory_not_vcpu() {
        let Some((_test, db)) = db().await else {
            return;
        };
        let pool = db.pool();
        let host = healthy_host(pool, "a", "node-1").await;
        let subnet = subnet_with_gateway(pool, host).await;
        sqlx::query("UPDATE vpc_gateways SET memory_mib = 128")
            .execute(pool)
            .await
            .expect("size gateway");
        another_gateway(pool, Some(host), Some(128)).await;
        vm_on_host(pool, host, subnet).await;

        let candidate = candidates(pool)
            .await
            .expect("placement candidates")
            .remove(0);
        assert_eq!(candidate.used_vcpu, 2);
        assert_eq!(candidate.used_memory_mib, 1280);
    }

    #[tokio::test]
    async fn candidates_ignore_unplaced_or_unsized_gateways() {
        let Some((_test, db)) = db().await else {
            return;
        };
        let pool = db.pool();
        let host = healthy_host(pool, "a", "node-1").await;
        subnet_with_gateway(pool, host).await;
        another_gateway(pool, None, Some(128)).await;

        let candidate = candidates(pool)
            .await
            .expect("placement candidates")
            .remove(0);
        assert_eq!(candidate.used_memory_mib, 0);
    }

    #[tokio::test]
    async fn pick_host_skips_a_host_without_room_for_a_gateway() {
        let Some((_test, db)) = db().await else {
            return;
        };
        let pool = db.pool();
        let first = healthy_host(pool, "a", "node-1").await;
        let second = healthy_host(pool, "b", "node-2").await;
        let subnet = subnet_with_gateway(pool, first).await;
        vm_on_host(pool, first, subnet).await;
        sqlx::query("UPDATE vpc_gateways SET memory_mib = 128")
            .execute(pool)
            .await
            .expect("size first gateway");
        another_gateway(pool, Some(second), Some(128)).await;
        sqlx::query(
            "UPDATE hosts SET memory_limit_mib = CASE
                WHEN id = $1 THEN 1024 + 128 + 64 ELSE 128 + 128 END",
        )
        .bind(first)
        .execute(pool)
        .await
        .expect("set host capacity");

        assert_eq!(pick_host(pool, 64).await.unwrap().unwrap().0, first);
        assert_eq!(pick_host(pool, 128).await.unwrap().unwrap().0, second);
        assert_eq!(pick_host(pool, 129).await.unwrap(), None);
    }

    #[tokio::test]
    async fn pick_host_respects_the_memory_limit() {
        let Some((_test, db)) = db().await else {
            return;
        };
        let pool = db.pool();
        let host = healthy_host(pool, "a", "node-1").await; // 32 GiB, default limit 28 GiB
        assert!(pick_host(pool, 28672).await.unwrap().is_some());
        assert_eq!(pick_host(pool, 28673).await.unwrap(), None);
        // The set limit replaces the default; NULL goes back to it.
        assert!(set_memory_limit_mib(pool, host, Some(1024)).await.unwrap());
        assert!(pick_host(pool, 1024).await.unwrap().is_some());
        assert_eq!(pick_host(pool, 1025).await.unwrap(), None);
        assert!(set_memory_limit_mib(pool, host, None).await.unwrap());
        assert!(pick_host(pool, 28672).await.unwrap().is_some());
    }
}
