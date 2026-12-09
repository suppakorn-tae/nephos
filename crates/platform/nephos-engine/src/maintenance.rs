//! Periodic housekeeping that is not tied to one resource: the orphan VMID reaper.

use std::time::Duration;

use sqlx::PgPool;

/// Time between orphan VMID reaper passes.
pub const VMID_REAP_INTERVAL: Duration = Duration::from_secs(600);

/// A VMID younger than this is never reaped, so a create that just allocated one isn't cut off.
pub const VMID_REAP_GRACE_MINUTES: i32 = 15;

/// One reaper pass. Returns how many VMIDs were freed, or zero on a logged error.
pub async fn reap_vmids_once(pool: &PgPool) -> u64 {
    match nephos_ipam::reap_orphan_vmid(pool, VMID_REAP_GRACE_MINUTES).await {
        Ok(n) => {
            if n > 0 {
                tracing::info!(reaped = n, "freed orphan VMIDs");
            }
            n
        }
        Err(error) => {
            tracing::warn!(%error, "VMID reaper failed");
            0
        }
    }
}

/// Runs [`reap_vmids_once`] every `interval` until the task is cancelled.
pub async fn run_vmid_reaper(pool: PgPool, interval: Duration) {
    let mut ticker = tokio::time::interval(interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        ticker.tick().await;
        reap_vmids_once(&pool).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nephos_store::{Database, TestDatabase};

    async fn test_db() -> Option<(TestDatabase, Database)> {
        let test = match TestDatabase::new().await {
            Ok(test) => test,
            Err(error) => {
                eprintln!("nephos-engine maintenance: no test Postgres: {error}");
                return None;
            }
        };
        let db = Database::connect(test.url())
            .await
            .expect("migrate test DB");
        Some((test, db))
    }

    async fn insert_vmid(pool: &PgPool, vmid: i32, age_minutes: i32) {
        sqlx::query(
            "insert into vmids (vmid, purpose, allocated_at)
             values ($1, 'vm', now() - make_interval(mins => $2))",
        )
        .bind(vmid)
        .bind(age_minutes)
        .execute(pool)
        .await
        .expect("insert VMID allocation");
    }

    async fn vmid_is_allocated(pool: &PgPool, vmid: i32) -> bool {
        sqlx::query_scalar("select exists (select 1 from vmids where vmid = $1)")
            .bind(vmid)
            .fetch_one(pool)
            .await
            .expect("read VMID allocation")
    }

    #[tokio::test]
    async fn reaps_an_old_unreferenced_vmid() {
        let Some((_test, db)) = test_db().await else {
            return;
        };
        let pool = db.pool();
        insert_vmid(pool, 10_000, 60).await;
        assert_eq!(reap_vmids_once(pool).await, 1);
        assert!(!vmid_is_allocated(pool, 10_000).await);
        assert_eq!(reap_vmids_once(pool).await, 0);
    }

    #[tokio::test]
    async fn keeps_a_young_vmid() {
        let Some((_test, db)) = test_db().await else {
            return;
        };
        let pool = db.pool();
        insert_vmid(pool, 10_000, 0).await;
        assert_eq!(reap_vmids_once(pool).await, 0);
        assert!(vmid_is_allocated(pool, 10_000).await);
    }

    #[tokio::test]
    async fn keeps_a_referenced_vmid() {
        let Some((_test, db)) = test_db().await else {
            return;
        };
        let pool = db.pool();
        insert_vmid(pool, 10_000, 60).await;
        sqlx::query(
            "with project as (insert into projects (name) values ('test-project') returning id),
             vpc_resource as (
                 insert into resources (project_id, kind, name)
                 select id, 'vpc', 'test-vpc' from project returning id, project_id
             ), vpc as (
                 insert into vpcs (id, vrf_vni, sdn_zone)
                 select id, 1000, 'nxa1b2c3' from vpc_resource returning id
             ), subnet_resource as (
                 insert into resources (project_id, kind, name, parent_id)
                 select project_id, 'subnet', 'test-subnet', id from vpc_resource
                 returning id, project_id, parent_id
             ), subnet as (
                 insert into subnets (id, vpc_id, cidr, vni, vnet_id)
                 select id, parent_id, '10.10.40.0/24', 1000, 'nxa1b2c3' from subnet_resource returning id
             ), release as (
                 insert into image_releases (project_id, distro, release, display_name)
                 select id, 'debian', '12', 'Debian 12' from project returning id
             ), build as (
                 insert into image_builds (release_id, serial, reason)
                 select id, '1', 'manual' from release returning id
             ), storage as (
                 insert into storage_classes (name) values ('test-storage') returning id
             ), vm as (
                 insert into resources (project_id, kind, name, parent_id)
                 select project_id, 'vm', 'test-vm', id from subnet_resource returning id
             )
             insert into virtual_machines
                 (id, vmid, subnet_id, image_build_id, boot_storage_class_id, vcpu, memory_mib,
                  boot_disk_gib, mac_address, login_user)
             select vm.id, $1, subnet.id, build.id, storage.id, 1, 1024, 20, '02:00:00:00:00:01', 'nephos'
             from vm, subnet, build, storage",
        )
        .bind(10_000)
        .execute(pool)
        .await
        .expect("insert VM referencing the old allocation");
        // Reaping another old VMID in the same pass proves the reference was
        // skipped by the query, rather than the whole reaper pass failing.
        insert_vmid(pool, 10_001, 60).await;
        assert_eq!(reap_vmids_once(pool).await, 1);
        assert!(vmid_is_allocated(pool, 10_000).await);
    }

    async fn wait_until_reaped(pool: &PgPool, vmid: i32) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while vmid_is_allocated(pool, vmid).await {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("VMID reaped before timeout");
    }

    #[tokio::test]
    async fn run_vmid_reaper_ticks() {
        let Some((_test, db)) = test_db().await else {
            return;
        };
        let pool = db.pool();
        insert_vmid(pool, 10_000, 60).await;
        let task = tokio::spawn(run_vmid_reaper(pool.clone(), Duration::from_millis(100)));
        wait_until_reaped(pool, 10_000).await;
        insert_vmid(pool, 10_001, 60).await;
        wait_until_reaped(pool, 10_001).await;
        task.abort();
        assert!(task.await.expect_err("task aborted").is_cancelled());
    }
}
