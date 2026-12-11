//! Tests for the host inventory and the placement read (hosts.rs).

use super::*;
use crate::{Database, TestDatabase};
use nephos_sched::{ClusterLimits, PlacementError, Reason, Request, Thresholds, place};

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
    let c = candidates(pool, 0).await.unwrap();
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
    let cands = candidates(pool, 0).await.unwrap();
    assert!(
        cands
            .iter()
            .all(|c| c.used_vcpu == 0 && c.used_memory_mib == 0)
    );
    let p = place(
        &cands,
        &req,
        Thresholds::default(),
        ClusterLimits::default(),
    )
    .unwrap();
    assert!(ids.contains(&p.host_id));

    // Maintenance takes a host out; the other one is chosen.
    set_maintenance(pool, ids[0], true).await.unwrap();
    set_maintenance(pool, ids[1], false).await.unwrap();
    let cands = candidates(pool, 0).await.unwrap();
    assert_eq!(
        place(
            &cands,
            &req,
            Thresholds::default(),
            ClusterLimits::default()
        )
        .unwrap()
        .host_id,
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

#[tokio::test]
async fn lock_candidate_matches_candidates() {
    let Some((_t, db)) = db().await else { return };
    let pool = db.pool();
    let first = upsert_host(pool, &inv("node-1", 16)).await.unwrap();
    let second = upsert_host(pool, &inv("node-2", 8)).await.unwrap();
    set_memory_limit_mib(pool, first, Some(8192)).await.unwrap();
    set_maintenance(pool, second, true).await.unwrap();
    let now = OffsetDateTime::now_utc();
    upsert_storage(pool, first, &st("local-lvm", 100), now)
        .await
        .unwrap();
    upsert_storage(pool, second, &st("local-lvm", 200), now)
        .await
        .unwrap();

    let expected = candidates(pool, 64).await.unwrap();
    assert_eq!(expected.len(), 2);
    let mut tx = pool.begin().await.unwrap();
    for candidate in expected {
        assert_eq!(
            lock_candidate(&mut tx, candidate.id, 64).await.unwrap(),
            Some(candidate)
        );
    }
    assert_eq!(
        lock_candidate(&mut tx, Uuid::nil(), 64).await.unwrap(),
        None
    );
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn candidates_default_to_memory_minus_4_gib_and_all_threads() {
    let Some((_t, db)) = db().await else { return };
    let pool = db.pool();
    let h = upsert_host(pool, &inv("node-1", 16)).await.unwrap();

    let c = candidates(pool, 0).await.unwrap().remove(0);
    assert_eq!(c.id, h);
    // NULL limit: all 16 threads, and 32 GiB minus the 4 GiB headroom.
    assert_eq!(c.cpu_thread_limit, 16);
    assert_eq!(c.memory_limit_mib, 32768 - 4096);
    // The raw columns stay NULL until an admin sets them.
    let hosts = list(pool).await.unwrap();
    assert_eq!(hosts[0].cpu_thread_limit, None);
    assert_eq!(hosts[0].memory_limit_mib, None);
}

#[tokio::test]
async fn candidates_use_the_set_limits() {
    let Some((_t, db)) = db().await else { return };
    let pool = db.pool();
    let h = upsert_host(pool, &inv("node-1", 16)).await.unwrap();

    assert!(set_cpu_thread_limit(pool, h, Some(8)).await.unwrap());
    assert!(set_memory_limit_mib(pool, h, Some(16384)).await.unwrap());
    let c = candidates(pool, 0).await.unwrap().remove(0);
    assert_eq!(c.cpu_thread_limit, 8);
    assert_eq!(c.memory_limit_mib, 16384);

    // NULL goes back to the defaults.
    assert!(set_cpu_thread_limit(pool, h, None).await.unwrap());
    assert!(set_memory_limit_mib(pool, h, None).await.unwrap());
    let c = candidates(pool, 0).await.unwrap().remove(0);
    assert_eq!(c.cpu_thread_limit, 16);
    assert_eq!(c.memory_limit_mib, 32768 - 4096);

    // An unknown host is reported, not written.
    assert!(
        !set_cpu_thread_limit(pool, Uuid::nil(), Some(4))
            .await
            .unwrap()
    );
    assert!(
        !set_memory_limit_mib(pool, Uuid::nil(), Some(4))
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn a_tiny_host_defaults_to_zero_memory() {
    let Some((_t, db)) = db().await else { return };
    let pool = db.pool();
    // 0001's `hosts_check1` tied the old reserve column (default 4 GiB) to
    // memory_mib; #452 dropped the column and the check went with it, so a
    // host at or below 4 GiB can exist now.
    // 2 GiB of memory: greatest(2048 - 4096, 0) = 0, so no VM fits by default.
    sqlx::query(
        "INSERT INTO hosts (name, pve_node, cpu_threads, memory_mib) \
                 VALUES ('tiny', 'node-tiny', 4, 2048)",
    )
    .execute(pool)
    .await
    .unwrap();

    let c = candidates(pool, 0).await.unwrap().remove(0);
    assert_eq!(c.cpu_thread_limit, 4);
    assert_eq!(c.memory_limit_mib, 0);
    assert_eq!(c.free_memory_mib(), 0);
}

#[tokio::test]
async fn disk_limit_refuses_a_placement_that_would_pass_it() {
    let Some((_t, db)) = db().await else { return };
    let pool = db.pool();
    let now = OffsetDateTime::now_utc();
    let class: (Uuid,) =
        sqlx::query_as("INSERT INTO storage_classes (name) VALUES ('fast') RETURNING id")
            .fetch_one(pool)
            .await
            .unwrap();
    let h = upsert_host(pool, &inv("node-1", 16)).await.unwrap();
    let s = upsert_storage(pool, h, &st("local-lvm", 100), now)
        .await
        .unwrap();
    set_storage_class(pool, s, Some(class.0)).await.unwrap();
    // 100 GiB used + 20 GiB disk = 120 GiB, past the 100 GiB disk limit.
    assert_eq!(
        sqlx::query("UPDATE host_storages SET disk_limit_gib = 100 WHERE id = $1")
            .bind(s)
            .execute(pool)
            .await
            .unwrap()
            .rows_affected(),
        1
    );
    let cands = candidates(pool, 0).await.unwrap();
    assert_eq!(cands.len(), 1);
    assert_eq!(cands[0].storages[0].disk_limit_gib, Some(100));
    let req = Request {
        vcpu: 2,
        memory_mib: 4096,
        disk_bytes: 20 << 30,
        storage_class: class.0,
        pinned_host: None,
    };
    assert_eq!(
        place(
            &cands,
            &req,
            Thresholds::default(),
            ClusterLimits::default()
        ),
        Err(PlacementError::NoCapacity(vec![(
            cands[0].id,
            Reason::StorageOverDiskLimit {
                disk_limit_gib: 100
            }
        )]))
    );
}
