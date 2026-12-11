//! VPC gateway placement and host config versions (NET-11).

use std::time::Duration;

use sqlx::{PgConnection, PgExecutor};
use uuid::Uuid;

use crate::Result;
use crate::hosts::DEFAULT_MEMORY_HEADROOM_MIB;

/// Maximum age of the last heartbeat for a gateway host.
pub const HEALTHY_WITHIN: Duration = Duration::from_secs(300);

/// Cores of one VPC gateway container; must match nephos-prov-gateway's CORES.
pub const GATEWAY_VCPU: i64 = 1;

/// Selects an enrolled host with a recent heartbeat, enough free memory,
/// maintenance disabled, and a storage mapped to the default class.
/// Prefers the fewest gateways, then the first host by name. Returns its ID
/// and Proxmox node name, or `None` when no host qualifies. Placed Virtual
/// Machines count their memory plus a per-VM overhead (`overhead_mib`,
/// CAP-11), so the caller reads `settings::vm_memory_overhead_mib` first.
/// The caller must keep the transaction open until it records the placement
/// so the chosen host stays locked against concurrent updates.
pub async fn pick_host(
    db: &mut PgConnection,
    need_memory_mib: u32,
    overhead_mib: u32,
) -> Result<Option<(Uuid, String)>> {
    let mut rejected = Vec::new();
    for _ in 0..3 {
        let Some(id) = eligible_host(db, need_memory_mib, overhead_mib, None, &rejected).await?
        else {
            return Ok(None);
        };
        if let Some(node) = lock_host(db, id).await? {
            // Read Committed gets a new snapshot after any lock wait, including
            // reservations committed by the preceding holder of the host lock.
            if eligible_host(db, need_memory_mib, overhead_mib, Some(id), &[])
                .await?
                .is_some()
            {
                return Ok(Some((id, node)));
            }
        }
        rejected.push(id);
    }
    Ok(None)
}

/// Locks the host before a caller locks its gateway row. Returns the Proxmox node.
pub async fn lock_host(db: &mut PgConnection, host_id: Uuid) -> Result<Option<String>> {
    Ok(
        sqlx::query_scalar("SELECT pve_node FROM hosts WHERE id = $1 FOR NO KEY UPDATE")
            .bind(host_id)
            .fetch_optional(db)
            .await?,
    )
}

async fn eligible_host(
    db: &mut PgConnection,
    need_memory_mib: u32,
    overhead_mib: u32,
    host_id: Option<Uuid>,
    rejected: &[Uuid],
) -> Result<Option<Uuid>> {
    Ok(sqlx::query_scalar(
        "SELECT h.id FROM hosts h
         WHERE NOT h.maintenance AND h.agent_cert_fingerprint IS NOT NULL
           AND h.agent_seen_at > statement_timestamp() - make_interval(secs => $1)
           AND ($5::uuid IS NULL OR h.id = $5)
           AND NOT (h.id = ANY($6::uuid[]))
           AND EXISTS (SELECT 1 FROM host_storages hs
                       JOIN storage_classes sc ON sc.id = hs.storage_class_id
                       WHERE hs.host_id = h.id AND sc.is_default)
           AND coalesce(h.memory_limit_mib, greatest(h.memory_mib - $3, 0))
               - COALESCE((SELECT sum(memory_mib) FROM virtual_machines WHERE host_id = h.id), 0)
               - COALESCE((SELECT sum(memory_mib) FROM vpc_gateways WHERE host_id = h.id), 0)
               - COALESCE((SELECT count(*) FROM virtual_machines WHERE host_id = h.id) * $4, 0) >= $2
         ORDER BY (SELECT count(*) FROM vpc_gateways g WHERE g.host_id = h.id), h.name
         LIMIT 1",
    )
    .bind(HEALTHY_WITHIN.as_secs_f64())
    .bind(i64::from(need_memory_mib))
    .bind(DEFAULT_MEMORY_HEADROOM_MIB)
    .bind(i64::from(overhead_mib))
    .bind(host_id)
    .bind(rejected)
    .fetch_optional(db)
    .await?)
}

/// Checks whether this host still qualifies for gateway placement.
pub async fn host_is_healthy(db: impl PgExecutor<'_>, host_id: Uuid) -> Result<bool> {
    check_host(db, host_id, true).await
}

/// The host's agent is enrolled and was seen recently. Ignores maintenance for placed gateways.
pub async fn host_is_alive(db: impl PgExecutor<'_>, host_id: Uuid) -> Result<bool> {
    check_host(db, host_id, false).await
}

async fn check_host(
    db: impl PgExecutor<'_>,
    host_id: Uuid,
    exclude_maintenance: bool,
) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1 FROM hosts
             WHERE id = $1 AND agent_cert_fingerprint IS NOT NULL
               AND agent_seen_at > statement_timestamp() - make_interval(secs => $2)
               AND (NOT $3 OR NOT maintenance)
         )",
    )
    .bind(host_id)
    .bind(HEALTHY_WITHIN.as_secs_f64())
    .bind(exclude_maintenance)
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
#[path = "gateways_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "gateways_capacity_tests.rs"]
mod capacity_tests;
