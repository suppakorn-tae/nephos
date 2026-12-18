//! Host and storage inventory and the placement read (VM-10, CAP-01..04,
//! CAP-07, STO-09, AD-13).
//!
//! The inventory comes from Proxmox: a sync job turns `pve-client` results
//! into [`HostInventory`] / [`StorageInventory`] and calls [`upsert_host`] /
//! [`upsert_storage`]. Both are idempotent (ARC-03): running them twice with
//! the same input leaves the same rows, and they never overwrite what an
//! admin set (name, overcommit ratio, thread/memory limits, maintenance,
//! storage class).
//! [`candidates`] loads what `nephos_sched::place` needs; the per-host sums
//! of placed vCPUs and memory are answered from the covering index
//! `virtual_machines (host_id) INCLUDE (vcpu, memory_mib, power_state)`
//! (DB-11).

use nephos_sched::{Candidate, StorageCandidate};
use sqlx::{AssertSqlSafe, PgConnection, PgExecutor, PgPool};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::Result;

/// Memory headroom kept for Proxmox itself when a host has no memory limit
/// of its own (CAP-02): the default limit is `memory_mib - this`, at least 0.
pub const DEFAULT_MEMORY_HEADROOM_MIB: i64 = 4096;

/// What Proxmox tells us about a node.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostInventory {
    /// Proxmox node name (unique).
    pub pve_node: String,
    /// Hardware threads.
    pub cpu_threads: i16,
    /// Physical memory, MiB.
    pub memory_mib: i64,
}

/// What Proxmox tells us about a storage on a node.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StorageInventory {
    /// Proxmox storage name (`local-lvm`).
    pub pve_storage: String,
    /// Size in bytes.
    pub total_bytes: i64,
    /// Bytes used.
    pub used_bytes: i64,
}

/// A host row as the Hosts page shows it.
#[derive(Clone, Debug, sqlx::FromRow)]
pub struct Host {
    /// Row ID.
    pub id: Uuid,
    /// Display name.
    pub name: String,
    /// Proxmox node name.
    pub pve_node: String,
    /// Hardware threads.
    pub cpu_threads: i16,
    /// Physical memory, MiB.
    pub memory_mib: i64,
    /// vCPU overcommit ratio (CAP-01).
    pub cpu_overcommit_ratio: f64,
    /// Threads Nephos may use; `None` = all hardware threads (CAP-08).
    pub cpu_thread_limit: Option<i32>,
    /// Memory Nephos may use, MiB; `None` = memory minus the default
    /// headroom (CAP-02).
    pub memory_limit_mib: Option<i32>,
    /// Not accepting new VMs.
    pub maintenance: bool,
}

/// Creates the host for a Proxmox node, or refreshes its hardware figures.
/// A new host is named after its node and gets the column defaults (ratio
/// 1.50, no thread/memory limit, not in maintenance). Returns the host ID.
pub async fn upsert_host<'e>(db: impl PgExecutor<'e>, inv: &HostInventory) -> Result<Uuid> {
    let (id,): (Uuid,) = sqlx::query_as(
        "INSERT INTO hosts (name, pve_node, cpu_threads, memory_mib) VALUES ($1, $1, $2, $3) \
         ON CONFLICT (pve_node) DO UPDATE \
            SET cpu_threads = EXCLUDED.cpu_threads, memory_mib = EXCLUDED.memory_mib \
         RETURNING id",
    )
    .bind(&inv.pve_node)
    .bind(inv.cpu_threads)
    .bind(inv.memory_mib)
    .fetch_one(db)
    .await?;
    Ok(id)
}

/// Creates the storage row of a host, or refreshes its observed use. Keeps
/// the class an admin gave it. Returns the `host_storages` ID.
pub async fn upsert_storage<'e>(
    db: impl PgExecutor<'e>,
    host_id: Uuid,
    inv: &StorageInventory,
    observed_at: OffsetDateTime,
) -> Result<Uuid> {
    let (id,): (Uuid,) = sqlx::query_as(
        "INSERT INTO host_storages (host_id, pve_storage, total_bytes, used_bytes, observed_at) \
         VALUES ($1, $2, $3, $4, $5) \
         ON CONFLICT (host_id, pve_storage) DO UPDATE \
            SET total_bytes = EXCLUDED.total_bytes, used_bytes = EXCLUDED.used_bytes, \
                observed_at = EXCLUDED.observed_at \
         RETURNING id",
    )
    .bind(host_id)
    .bind(&inv.pve_storage)
    .bind(inv.total_bytes)
    .bind(inv.used_bytes)
    .bind(observed_at)
    .fetch_one(db)
    .await?;
    Ok(id)
}

/// Marks a host as (not) accepting new VMs (VM-10). Returns false if unknown.
pub async fn set_maintenance<'e>(
    db: impl PgExecutor<'e>,
    host_id: Uuid,
    maintenance: bool,
) -> Result<bool> {
    let done = sqlx::query("UPDATE hosts SET maintenance = $2 WHERE id = $1")
        .bind(host_id)
        .bind(maintenance)
        .execute(db)
        .await?;
    Ok(done.rows_affected() == 1)
}

/// Sets (`Some`) or clears (`None`) a host's exit priority: the host becomes
/// an exit node, or stops being one. Returns the previous priority, or
/// `None` when the host is unknown. A repeat with the same value changes
/// nothing.
pub async fn set_exit_priority<'e>(
    db: impl PgExecutor<'e>,
    host_id: Uuid,
    priority: Option<i16>,
) -> Result<Option<Option<i16>>> {
    let previous: Option<(Option<i16>,)> = sqlx::query_as(
        "WITH old AS (SELECT exit_priority FROM hosts WHERE id = $1 FOR UPDATE) \
         UPDATE hosts SET exit_priority = $2 FROM old WHERE hosts.id = $1 \
         RETURNING old.exit_priority",
    )
    .bind(host_id)
    .bind(priority)
    .fetch_optional(db)
    .await?;
    Ok(previous.map(|(p,)| p))
}

/// Sets the threads Nephos may use on a host (CAP-08); `None` goes back to
/// the default (all hardware threads). Returns false if unknown.
pub async fn set_cpu_thread_limit<'e>(
    db: impl PgExecutor<'e>,
    host_id: Uuid,
    limit: Option<i32>,
) -> Result<bool> {
    let done = sqlx::query("UPDATE hosts SET cpu_thread_limit = $2 WHERE id = $1")
        .bind(host_id)
        .bind(limit)
        .execute(db)
        .await?;
    Ok(done.rows_affected() == 1)
}

/// Sets the memory Nephos may use on a host, MiB (CAP-02); `None` goes back
/// to the default (memory minus the headroom). Returns false if unknown.
pub async fn set_memory_limit_mib<'e>(
    db: impl PgExecutor<'e>,
    host_id: Uuid,
    limit_mib: Option<i32>,
) -> Result<bool> {
    let done = sqlx::query("UPDATE hosts SET memory_limit_mib = $2 WHERE id = $1")
        .bind(host_id)
        .bind(limit_mib)
        .execute(db)
        .await?;
    Ok(done.rows_affected() == 1)
}

/// Gives a storage a class, or `None` to stop using it (STO-09). Returns
/// false if unknown.
pub async fn set_storage_class<'e>(
    db: impl PgExecutor<'e>,
    host_storage_id: Uuid,
    class_id: Option<Uuid>,
) -> Result<bool> {
    let done = sqlx::query("UPDATE host_storages SET storage_class_id = $2 WHERE id = $1")
        .bind(host_storage_id)
        .bind(class_id)
        .execute(db)
        .await?;
    Ok(done.rows_affected() == 1)
}

/// Sets a host's CPU overcommit ratio (CAP-01); the table requires >= 1.
pub async fn set_cpu_overcommit_ratio<'e>(
    db: impl PgExecutor<'e>,
    host_id: Uuid,
    ratio: f64,
) -> Result<bool> {
    let done =
        sqlx::query("UPDATE hosts SET cpu_overcommit_ratio = $2::float8::numeric WHERE id = $1")
            .bind(host_id)
            .bind(ratio)
            .execute(db)
            .await?;
    Ok(done.rows_affected() == 1)
}

/// All hosts, by name.
pub async fn list<'e>(db: impl PgExecutor<'e>) -> Result<Vec<Host>> {
    Ok(sqlx::query_as(
        "SELECT id, name, pve_node, cpu_threads, memory_mib, \
                cpu_overcommit_ratio::float8 AS cpu_overcommit_ratio, \
                cpu_thread_limit, memory_limit_mib, maintenance \
         FROM hosts ORDER BY name",
    )
    .fetch_all(db)
    .await?)
}

#[derive(sqlx::FromRow)]
struct HostRow {
    id: Uuid,
    cpu_threads: i16,
    cpu_overcommit_ratio: f64,
    memory_mib: i64,
    cpu_thread_limit: i32,
    memory_limit_mib: i64,
    maintenance: bool,
    used_vcpu: i64,
    used_memory_mib: i64,
}

#[derive(sqlx::FromRow)]
struct StorageRow {
    id: Uuid,
    host_id: Uuid,
    storage_class_id: Option<Uuid>,
    total_bytes: Option<i64>,
    used_bytes: Option<i64>,
    disk_limit_gib: Option<i32>,
}

const SELECT_STORAGE: &str = "SELECT s.id, s.host_id, s.storage_class_id, s.total_bytes, \
    s.disk_limit_gib, \
    (s.used_bytes::numeric + coalesce((SELECT sum(v.size_gib::numeric) * 1073741824 \
        FROM volumes v JOIN resources r ON r.id = v.id WHERE v.storage_id = s.id \
        AND (s.observed_at IS NULL OR r.status->>'disk_created_at' IS NULL \
             OR (r.status->>'disk_created_at')::timestamptz >= s.observed_at)), 0))::bigint \
        AS used_bytes FROM host_storages s";

impl StorageRow {
    fn candidate(&self) -> StorageCandidate {
        StorageCandidate {
            id: self.id,
            class_id: self.storage_class_id,
            total_bytes: self.total_bytes,
            used_bytes: self.used_bytes,
            disk_limit_gib: self.disk_limit_gib,
        }
    }
}

/// Loads every host with the vCPUs and memory already placed on it and its
/// storages: the input of `nephos_sched::place`. Capacity counts a per-VM
/// memory overhead (`overhead_mib`, from
/// `settings::vm_memory_overhead_mib`) and one core per VPC gateway
/// ([`crate::gateways::GATEWAY_VCPU`], CAP-11).
pub async fn candidates(db: &PgPool, overhead_mib: u32) -> Result<Vec<Candidate>> {
    read_candidates(&mut *db.acquire().await?, None, overhead_mib).await
}

/// Locks one host row and reads its placement view using the caller's
/// transaction. Storage rows in this view are read without a row lock.
/// Returns `None` if the host no longer exists.
pub async fn lock_candidate(
    tx: &mut PgConnection,
    host_id: Uuid,
    overhead_mib: u32,
) -> Result<Option<Candidate>> {
    let locked: Option<Uuid> = sqlx::query_scalar("SELECT id FROM hosts WHERE id = $1 FOR UPDATE")
        .bind(host_id)
        .fetch_optional(&mut *tx)
        .await?;
    if locked.is_none() {
        return Ok(None);
    }
    // Take a new READ COMMITTED snapshot after any lock wait so the sums
    // see reservations committed by the preceding holder of the host lock.
    Ok(read_candidates(tx, Some(host_id), overhead_mib)
        .await?
        .pop())
}

/// Locks the selected storage and reads its capacity in the caller's transaction.
/// Call after locking the host and VM rows. An inventory refresh of this row
/// updates only non-key columns and does not take a host or VM row lock.
pub async fn lock_storage_candidate(
    tx: &mut PgConnection,
    host_id: Uuid,
    storage_id: Uuid,
) -> Result<Option<StorageCandidate>> {
    let storage: Option<StorageRow> = sqlx::query_as(AssertSqlSafe(format!(
        "{SELECT_STORAGE} WHERE s.host_id = $1 AND s.id = $2 FOR UPDATE OF s"
    )))
    .bind(host_id)
    .bind(storage_id)
    .fetch_optional(tx)
    .await?;
    Ok(storage.as_ref().map(StorageRow::candidate))
}

async fn read_candidates(
    db: &mut PgConnection,
    host_id: Option<Uuid>,
    overhead_mib: u32,
) -> Result<Vec<Candidate>> {
    // The sums read only (host_id, vcpu, memory_mib, power_state): the
    // covering index of DB-11 answers them without touching the table.
    let hosts: Vec<HostRow> = sqlx::query_as(
        "SELECT h.id, h.cpu_threads, h.cpu_overcommit_ratio::float8 AS cpu_overcommit_ratio, \
                h.memory_mib, \
                coalesce(h.cpu_thread_limit, h.cpu_threads)::int AS cpu_thread_limit, \
                coalesce(h.memory_limit_mib, \
                    greatest(h.memory_mib - $1, 0))::bigint AS memory_limit_mib, \
                h.maintenance, \
                (COALESCE(u.vcpu, 0) + COALESCE(g.gateways, 0) * $3)::bigint AS used_vcpu, \
                (COALESCE(u.memory_mib, 0) + COALESCE(g.memory_mib, 0) \
                    + COALESCE(u.vms, 0) * $2)::bigint AS used_memory_mib \
         FROM hosts h \
         LEFT JOIN (SELECT host_id, sum(vcpu) AS vcpu, sum(memory_mib) AS memory_mib, \
                           count(*) AS vms \
                    FROM virtual_machines \
                    WHERE host_id IS NOT NULL AND ($4::uuid IS NULL OR host_id = $4) \
                    GROUP BY host_id) u \
                ON u.host_id = h.id \
         LEFT JOIN (SELECT host_id, sum(memory_mib) AS memory_mib, count(*) AS gateways \
                    FROM vpc_gateways \
                    WHERE host_id IS NOT NULL AND ($4::uuid IS NULL OR host_id = $4) \
                    GROUP BY host_id) g \
                ON g.host_id = h.id \
         WHERE $4::uuid IS NULL OR h.id = $4 \
         ORDER BY h.id",
    )
    .bind(DEFAULT_MEMORY_HEADROOM_MIB)
    .bind(i64::from(overhead_mib))
    .bind(crate::gateways::GATEWAY_VCPU)
    .bind(host_id)
    .fetch_all(&mut *db)
    .await?;
    let storages: Vec<StorageRow> = sqlx::query_as(AssertSqlSafe(format!(
        "{SELECT_STORAGE} WHERE $1::uuid IS NULL OR s.host_id = $1 ORDER BY s.id"
    )))
    .bind(host_id)
    .fetch_all(db)
    .await?;
    Ok(hosts
        .into_iter()
        .map(|h| Candidate {
            id: h.id,
            cpu_threads: u32::try_from(h.cpu_threads).unwrap_or(0),
            cpu_thread_limit: u32::try_from(h.cpu_thread_limit).unwrap_or(0),
            cpu_overcommit_ratio: h.cpu_overcommit_ratio,
            memory_mib: h.memory_mib,
            memory_limit_mib: h.memory_limit_mib,
            maintenance: h.maintenance,
            used_vcpu: h.used_vcpu,
            used_memory_mib: h.used_memory_mib,
            storages: storages
                .iter()
                .filter(|s| s.host_id == h.id)
                .map(StorageRow::candidate)
                .collect(),
        })
        .collect())
}

#[cfg(test)]
#[path = "hosts_tests.rs"]
mod tests;
