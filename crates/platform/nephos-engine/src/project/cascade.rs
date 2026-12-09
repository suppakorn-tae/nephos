//! Deletes project resources children-first and releases their VMIDs.

use nephos_ipam::release_vmid_in;
use sqlx::PgPool;
use uuid::Uuid;

use super::{Error, Result};

/// Deletes every resource owned by the project and releases its VMID
/// allocations in one transaction. Children are deleted before parents
/// (ARC-08). A missing or already-empty project is a no-op (ARC-03).
pub async fn cascade_delete_project(pool: &PgPool, project_id: Uuid) -> Result<()> {
    let mut tx = pool.begin().await?;
    // Serialize cascades before reading any VMID a previous cascade might release.
    let project = sqlx::query_scalar::<_, Uuid>("select id from projects where id = $1 for update")
        .bind(project_id)
        .fetch_optional(&mut *tx)
        .await?;
    if project.is_none() {
        return Ok(());
    }

    // Capture VMIDs before resources are deleted. The `vmids` table is
    // separate from `resources` and has `on delete restrict` FKs from
    // `virtual_machines` and `vpc_gateways`, so VMIDs must be released after
    // the rows that reference them are gone.
    let vmids: Vec<i32> = sqlx::query_scalar(
        "select v.vmid from virtual_machines v
         join resources r on r.id = v.id
         where r.project_id = $1 and r.kind = 'vm' and v.vmid is not null
         union
         select g.ct_vmid from vpc_gateways g
         join resources r on r.id = g.id
         where r.project_id = $1 and r.kind = 'gateway' and g.ct_vmid is not null",
    )
    .bind(project_id)
    .fetch_all(&mut *tx)
    .await?;

    // Delete all project resources children-first. The `parent_id` FK is
    // `on delete restrict`, so a parent cannot be deleted before its
    // children. Repeatedly delete leaf resources (no children within the
    // project) until none remain. Subtype rows cascade from `resources`.
    loop {
        let done = sqlx::query(
            "delete from resources r
             where r.project_id = $1
               and not exists (
                 select 1 from resources c
                 where c.project_id = $1 and c.parent_id = r.id
               )",
        )
        .bind(project_id)
        .execute(&mut *tx)
        .await?;
        if done.rows_affected() == 0 {
            break;
        }
    }

    // Release orphaned VMIDs now that nothing references them. Idempotent:
    // releasing an already-released VMID is a no-op.
    for vmid in vmids {
        release_vmid_in(&mut tx, vmid).await.map_err(|error| {
            Error::Sql(match error {
                nephos_ipam::Error::Sql(source) => source,
                other => sqlx::Error::Protocol(other.to_string()),
            })
        })?;
    }

    tx.commit().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use nephos_ipam::{VmidPurpose, allocate_vmid_in};
    use tokio::time::{sleep, timeout};

    use super::*;
    use crate::project::tests::{insert_project, test_db};

    #[tokio::test]
    async fn concurrent_cascade_preserves_reused_vmid() {
        let Some((_test, db)) = test_db().await else {
            return;
        };
        let pool = db.pool();
        let project_id = insert_project(pool, "test-project-concurrent-delete").await;

        let mut tx = pool.begin().await.expect("begin gateway fixture");
        let vpc_id: Uuid = sqlx::query_scalar(
            "insert into resources (project_id, kind, name)
             values ($1, 'vpc', 'test-vpc') returning id",
        )
        .bind(project_id)
        .fetch_one(&mut *tx)
        .await
        .expect("insert vpc resource");
        sqlx::query("insert into vpcs (id, vrf_vni, sdn_zone) values ($1, 1000, 'nxa1b2c3')")
            .bind(vpc_id)
            .execute(&mut *tx)
            .await
            .expect("insert vpc subtype");
        let gateway_id: Uuid = sqlx::query_scalar(
            "insert into resources (project_id, kind, name, parent_id)
             values ($1, 'gateway', 'test-gateway', $2) returning id",
        )
        .bind(project_id)
        .bind(vpc_id)
        .fetch_one(&mut *tx)
        .await
        .expect("insert gateway resource");
        let vmid = allocate_vmid_in(&mut tx, VmidPurpose::Gateway, 10_000)
            .await
            .expect("reserve gateway VMID");
        sqlx::query("insert into vpc_gateways (id, vpc_id, ct_vmid) values ($1, $2, $3)")
            .bind(gateway_id)
            .bind(vpc_id)
            .bind(vmid)
            .execute(&mut *tx)
            .await
            .expect("insert gateway subtype");
        tx.commit().await.expect("commit gateway fixture");

        let mut tx = pool.begin().await.expect("begin first cascade transaction");
        let blocker_pid: i32 =
            sqlx::query_scalar("select pg_backend_pid() from projects where id = $1 for update")
                .bind(project_id)
                .fetch_one(&mut *tx)
                .await
                .expect("lock project");
        // The old cascade skipped the project lock. Holding the gateway row
        // also stops that ordering, after it has already captured the VMID.
        sqlx::query("select id from resources where id = $1 for update")
            .bind(gateway_id)
            .fetch_one(&mut *tx)
            .await
            .expect("lock gateway resource");

        let competing_pool = pool.clone();
        let competing =
            tokio::spawn(async move { cascade_delete_project(&competing_pool, project_id).await });
        timeout(Duration::from_secs(5), async {
            loop {
                let waiting: bool = sqlx::query_scalar(
                    "select exists (
                        select 1 from pg_stat_activity
                        where datname = current_database()
                          and $1 = any(pg_blocking_pids(pid))
                    )",
                )
                .bind(blocker_pid)
                .fetch_one(pool)
                .await
                .expect("check whether competing cascade is blocked");
                if waiting {
                    break;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("competing cascade waits for the first transaction");

        sqlx::query("delete from resources where id = $1")
            .bind(gateway_id)
            .execute(&mut *tx)
            .await
            .expect("remove gateway resource");
        assert!(
            release_vmid_in(&mut tx, vmid)
                .await
                .expect("release old gateway VMID")
        );
        assert_eq!(
            allocate_vmid_in(&mut tx, VmidPurpose::Vm, vmid)
                .await
                .expect("reserve replacement VMID"),
            vmid
        );
        tx.commit()
            .await
            .expect("commit the first cascade transaction");

        timeout(Duration::from_secs(5), competing)
            .await
            .expect("competing cascade finishes")
            .expect("competing cascade task")
            .expect("competing cascade succeeds");

        let purpose: Option<String> =
            sqlx::query_scalar("select purpose::text from vmids where vmid = $1")
                .bind(vmid)
                .fetch_optional(pool)
                .await
                .expect("read replacement VMID");
        assert_eq!(purpose.as_deref(), Some("vm"), "replacement VMID remains");
        let resource_count: i64 =
            sqlx::query_scalar("select count(*) from resources where project_id = $1")
                .bind(project_id)
                .fetch_one(pool)
                .await
                .expect("count remaining resources");
        assert_eq!(resource_count, 0);
    }
}
