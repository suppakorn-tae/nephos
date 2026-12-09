//! Host and storage inventory and the placement read (VM-10, CAP-01..04,
//! CAP-07, STO-09, AD-13).
//!
//! The inventory comes from Proxmox: a sync job turns `pve-client` results
//! into [`HostInventory`] / [`StorageInventory`] and calls [`upsert_host`] /
//! [`upsert_storage`]. Both are idempotent (ARC-03): running them twice with
//! the same input leaves the same rows, and they never overwrite what an
//! admin set (name, overcommit ratio, reserve, maintenance, storage class).
//! [`candidates`] loads what `nephos_sched::place` needs; the per-host sums
//! of placed vCPUs and memory are answered from the covering index
//! `virtual_machines (host_id) INCLUDE (vcpu, memory_mib, power_state)`
//! (DB-11).

use nephos_sched::{Candidate, StorageCandidate};
use sqlx::PgExecutor;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::Result;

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
    /// Memory reserved for Proxmox, MiB.
    pub memory_reserve_mib: i32,
    /// Not accepting new VMs.
    pub maintenance: bool,
}

/// Creates the host for a Proxmox node, or refreshes its hardware figures.
/// A new host is named after its node and gets the column defaults (ratio
/// 1.50, reserve 4096 MiB, not in maintenance). Returns the host ID.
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
                memory_reserve_mib, maintenance \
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
    memory_reserve_mib: i32,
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
}

/// Loads every host with the vCPUs and memory already placed on it and its
/// storages: the input of `nephos_sched::place`. Uses two plain reads; run
/// them on one connection or transaction for a consistent view.
pub async fn candidates(db: &sqlx::PgPool) -> Result<Vec<Candidate>> {
    // The sums read only (host_id, vcpu, memory_mib, power_state): the
    // covering index of DB-11 answers them without touching the table.
    let hosts: Vec<HostRow> = sqlx::query_as(
        "SELECT h.id, h.cpu_threads, h.cpu_overcommit_ratio::float8 AS cpu_overcommit_ratio, \
                h.memory_mib, h.memory_reserve_mib, h.maintenance, \
                COALESCE(u.vcpu, 0)::bigint AS used_vcpu, \
                (COALESCE(u.memory_mib, 0) + COALESCE(g.memory_mib, 0))::bigint AS used_memory_mib \
         FROM hosts h \
         LEFT JOIN (SELECT host_id, sum(vcpu) AS vcpu, sum(memory_mib) AS memory_mib \
                    FROM virtual_machines WHERE host_id IS NOT NULL GROUP BY host_id) u \
                ON u.host_id = h.id \
         LEFT JOIN (SELECT host_id, sum(memory_mib) AS memory_mib \
                    FROM vpc_gateways WHERE host_id IS NOT NULL GROUP BY host_id) g \
                ON g.host_id = h.id \
         ORDER BY h.id",
    )
    .fetch_all(db)
    .await?;
    let storages: Vec<StorageRow> = sqlx::query_as(
        "SELECT id, host_id, storage_class_id, total_bytes, used_bytes \
         FROM host_storages ORDER BY id",
    )
    .fetch_all(db)
    .await?;
    Ok(hosts
        .into_iter()
        .map(|h| Candidate {
            id: h.id,
            cpu_threads: u32::try_from(h.cpu_threads).unwrap_or(0),
            cpu_overcommit_ratio: h.cpu_overcommit_ratio,
            memory_mib: h.memory_mib,
            memory_reserve_mib: i64::from(h.memory_reserve_mib),
            maintenance: h.maintenance,
            used_vcpu: h.used_vcpu,
            used_memory_mib: h.used_memory_mib,
            storages: storages
                .iter()
                .filter(|s| s.host_id == h.id)
                .map(|s| StorageCandidate {
                    id: s.id,
                    class_id: s.storage_class_id,
                    total_bytes: s.total_bytes,
                    used_bytes: s.used_bytes,
                })
                .collect(),
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Database, TestDatabase};
    use nephos_sched::{Request, Thresholds, place};

    async fn db() -> Option<(TestDatabase, Database)> {
        let test = match TestDatabase::new().await {
            Ok(t) => t,
            Err(e) => {
                eprintln!("nephos-store: no test Postgres (set NEPHOS_TEST_ADMIN_URL): {e}");
                return None;
            }
        };
        let db = Database::connect(test.url()).await.expect("connect");
        Some((test, db))
    }

    fn inv(node: &str, threads: i16) -> HostInventory {
        HostInventory {
            pve_node: node.into(),
            cpu_threads: threads,
            memory_mib: 32768,
        }
    }

    fn st(name: &str, used: i64) -> StorageInventory {
        StorageInventory {
            pve_storage: name.into(),
            total_bytes: 1000 << 30,
            used_bytes: used << 30,
        }
    }

    #[tokio::test]
    async fn upserts_are_idempotent_and_keep_admin_settings() {
        let Some((_t, db)) = db().await else { return };
        let pool = db.pool();
        let now = OffsetDateTime::now_utc();

        let a = upsert_host(pool, &inv("node-1", 16)).await.unwrap();
        set_maintenance(pool, a, true).await.unwrap();
        set_cpu_overcommit_ratio(pool, a, 2.0).await.unwrap();
        // Hardware changed, same node: same row, admin settings intact.
        let again = upsert_host(pool, &inv("node-1", 32)).await.unwrap();
        assert_eq!(a, again);
        let hosts = list(pool).await.unwrap();
        assert_eq!(hosts.len(), 1);
        assert_eq!(hosts[0].cpu_threads, 32);
        assert!(hosts[0].maintenance);
        assert_eq!(hosts[0].cpu_overcommit_ratio, 2.0);

        let class: (Uuid,) =
            sqlx::query_as("INSERT INTO storage_classes (name) VALUES ('fast') RETURNING id")
                .fetch_one(pool)
                .await
                .unwrap();
        let s = upsert_storage(pool, a, &st("local-lvm", 100), now)
            .await
            .unwrap();
        set_storage_class(pool, s, Some(class.0)).await.unwrap();
        let s2 = upsert_storage(pool, a, &st("local-lvm", 300), now)
            .await
            .unwrap();
        assert_eq!(s, s2);
        let c = candidates(pool).await.unwrap();
        assert_eq!(c[0].storages.len(), 1);
        assert_eq!(c[0].storages[0].class_id, Some(class.0));
        assert_eq!(c[0].storages[0].used_bytes, Some(300 << 30));
    }

    #[tokio::test]
    async fn candidates_feed_placement_and_the_covering_index_serves_the_sums() {
        let Some((_t, db)) = db().await else { return };
        let pool = db.pool();
        let now = OffsetDateTime::now_utc();
        let class: (Uuid,) =
            sqlx::query_as("INSERT INTO storage_classes (name) VALUES ('fast') RETURNING id")
                .fetch_one(pool)
                .await
                .unwrap();
        let mut ids = Vec::new();
        for node in ["node-1", "node-2"] {
            let h = upsert_host(pool, &inv(node, 16)).await.unwrap();
            let s = upsert_storage(pool, h, &st("local-lvm", 100), now)
                .await
                .unwrap();
            set_storage_class(pool, s, Some(class.0)).await.unwrap();
            ids.push(h);
        }
        let req = Request {
            vcpu: 2,
            memory_mib: 4096,
            disk_bytes: 20 << 30,
            storage_class: class.0,
            pinned_host: None,
        };
        let cands = candidates(pool).await.unwrap();
        assert!(
            cands
                .iter()
                .all(|c| c.used_vcpu == 0 && c.used_memory_mib == 0)
        );
        let p = place(&cands, &req, Thresholds::default()).unwrap();
        assert!(ids.contains(&p.host_id));

        // Maintenance takes a host out; the other one is chosen.
        set_maintenance(pool, ids[0], true).await.unwrap();
        set_maintenance(pool, ids[1], false).await.unwrap();
        let cands = candidates(pool).await.unwrap();
        assert_eq!(
            place(&cands, &req, Thresholds::default()).unwrap().host_id,
            ids[1]
        );

        // The sums are a plain index scan on virtual_machines (host_id). With
        // an empty table the planner may pick a seq scan, so disable it to
        // prove the covering index exists and is usable for this query.
        let mut tx = pool.begin().await.unwrap();
        for setting in [
            "SET LOCAL enable_seqscan = off",
            "SET LOCAL enable_bitmapscan = off",
        ] {
            sqlx::query(setting).execute(&mut *tx).await.unwrap();
        }
        let plan: Vec<(String,)> = sqlx::query_as(
            "EXPLAIN SELECT host_id, sum(vcpu), sum(memory_mib) FROM virtual_machines \
             WHERE host_id IS NOT NULL GROUP BY host_id",
        )
        .fetch_all(&mut *tx)
        .await
        .unwrap();
        let plan: String = plan.into_iter().map(|r| r.0).collect::<Vec<_>>().join("\n");
        assert!(plan.contains("Index Only Scan"), "plan was:\n{plan}");
    }
}
