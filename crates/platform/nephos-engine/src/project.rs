//! Project lifecycle: default VPC + subnet on create, full cascade delete on delete.
//!
//! Project is a top-level resource kind that is not (yet) part of the closed
//! [`Kind`](nephos_core::kinds::Kind) set, so its lifecycle is managed here
//! instead of through a registered provider. On create, a default VPC and
//! subnet are added as child resources of the project. On delete, every
//! resource owned by the project is removed children-first (ARC-08) and its
//! IPAM/VMID allocations are released. Every step is idempotent (ARC-03):
//! running create or delete twice gives the same result, and partial failures
//! are safe to retry.

use nephos_core::ids::ResourceId;
use nephos_ipam::release_vmid;
use sqlx::PgPool;
use time::OffsetDateTime;
use uuid::Uuid;

mod error;
pub use self::error::{Error, Result};

/// Name of the project's first (default) VPC.
const DEFAULT_VPC_NAME: &str = "default-vpc";
/// Name of the project's first (default) subnet.
const DEFAULT_SUBNET_NAME: &str = "default-subnet";

/// Creates the project's default VPC and subnet as child resources and enqueues
/// reconcile jobs so the engine can provision them.
///
/// The VPC is top-level within the project (`parent_id = null`); the subnet is
/// owned by the VPC (`parent_id = vpc_id`). Idempotent: existing default
/// resources are adopted instead of duplicated, and the reconcile jobs use
/// dedupe keys so enqueueing twice creates no duplicate work.
pub async fn create_default_resources(
    pool: &PgPool,
    queue: &crate::queue::Queue,
    project_id: Uuid,
    now: OffsetDateTime,
) -> Result<(Uuid, Uuid)> {
    // Adopt existing default resources if any (idempotent re-create).
    let (vpc_id, subnet_id) = match existing_default_resources(pool, project_id).await? {
        Some((v, s)) => (v, s),
        None => {
            let vpc_id = ResourceId::new();
            let subnet_id = ResourceId::new();

            // VPC resource row: top-level within the project.
            sqlx::query(
                "insert into resources (id, project_id, kind, name, parent_id, generation, observed_generation, created_at, updated_at)
                 values ($1, $2, 'vpc', $3, null, 1, 0, $4, $4)",
            )
            .bind(vpc_id.as_uuid())
            .bind(project_id)
            .bind(DEFAULT_VPC_NAME)
            .bind(now)
            .execute(pool)
            .await?;

            // Subnet resource row: owned by the VPC.
            sqlx::query(
                "insert into resources (id, project_id, kind, name, parent_id, generation, observed_generation, created_at, updated_at)
                 values ($1, $2, 'subnet', $3, $4, 1, 0, $5, $5)",
            )
            .bind(subnet_id.as_uuid())
            .bind(project_id)
            .bind(DEFAULT_SUBNET_NAME)
            .bind(vpc_id.as_uuid())
            .bind(now)
            .execute(pool)
            .await?;

            (vpc_id.as_uuid(), subnet_id.as_uuid())
        }
    };

    // Enqueue reconcile jobs so the engine provisions the VPC and subnet.
    // Dedupe keys make retries safe (ARC-03).
    let _ = queue
        .enqueue(
            &crate::queue::NewJob::new("reconcile", format!("reconcile:vpc:{vpc_id}"))
                .for_resource(vpc_id),
        )
        .await;
    let _ = queue
        .enqueue(
            &crate::queue::NewJob::new("reconcile", format!("reconcile:subnet:{subnet_id}"))
                .for_resource(subnet_id),
        )
        .await;

    Ok((vpc_id, subnet_id))
}

/// Returns the ids of the project's default VPC and subnet, if they already
/// exist.
async fn existing_default_resources(
    pool: &PgPool,
    project_id: Uuid,
) -> Result<Option<(Uuid, Uuid)>> {
    let vpc_id: Option<Uuid> = sqlx::query_scalar(
        "select id from resources where project_id = $1 and kind = 'vpc' and name = $2",
    )
    .bind(project_id)
    .bind(DEFAULT_VPC_NAME)
    .fetch_optional(pool)
    .await?;
    let subnet_id: Option<Uuid> = sqlx::query_scalar(
        "select id from resources where project_id = $1 and kind = 'subnet' and name = $2",
    )
    .bind(project_id)
    .bind(DEFAULT_SUBNET_NAME)
    .fetch_optional(pool)
    .await?;
    Ok(match (vpc_id, subnet_id) {
        (Some(v), Some(s)) => Some((v, s)),
        _ => None,
    })
}

/// Deletes every resource owned by the project and releases its VMID
/// allocations. Children are deleted before parents (ARC-08). Idempotent:
/// already-deleted resources and already-released allocations are no-ops, and
/// partial failures are safe to retry.
pub async fn cascade_delete_project(pool: &PgPool, project_id: Uuid) -> Result<()> {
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
    .fetch_all(pool)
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
        .execute(pool)
        .await?;
        if done.rows_affected() == 0 {
            break;
        }
    }

    // Release orphaned VMIDs now that nothing references them. Idempotent:
    // releasing an already-released VMID is a no-op.
    for vmid in vmids {
        let _ = release_vmid(pool, vmid).await;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use nephos_store::{Database, TestDatabase};

    /// A migrated test database, or `None` when no test server is reachable.
    async fn test_db() -> Option<(TestDatabase, Database)> {
        let test = match TestDatabase::new().await {
            Ok(t) => t,
            Err(e) => {
                eprintln!("nephos-engine project: no test Postgres: {e}");
                return None;
            }
        };
        match Database::connect(test.url()).await {
            Ok(db) => Some((test, db)),
            Err(e) => {
                eprintln!("nephos-engine project: cannot migrate test database: {e}");
                None
            }
        }
    }

    fn now() -> OffsetDateTime {
        OffsetDateTime::now_utc()
    }

    /// Inserts a project row and returns its id.
    async fn insert_project(pool: &sqlx::PgPool, name: &str) -> Uuid {
        sqlx::query_scalar("insert into projects (name) values ($1) returning id")
            .bind(name)
            .fetch_one(pool)
            .await
            .expect("insert project")
    }

    #[tokio::test]
    async fn create_default_resources_makes_vpc_and_subnet() {
        let Some((_test, db)) = test_db().await else {
            return;
        };
        let pool = db.pool();
        let project_id = insert_project(pool, "test-project").await;
        let queue = crate::queue::Queue::new(pool);
        let now = now();

        let (vpc_id, subnet_id) = create_default_resources(pool, &queue, project_id, now)
            .await
            .expect("create default resources");

        // VPC is top-level within the project.
        let (vpc_kind, vpc_parent): (String, Option<Uuid>) =
            sqlx::query_as("select kind, parent_id from resources where id = $1")
                .bind(vpc_id)
                .fetch_one(pool)
                .await
                .expect("read vpc");
        assert_eq!(vpc_kind, "vpc");
        assert_eq!(vpc_parent, None);

        // Subnet is owned by the VPC.
        let (sub_kind, sub_parent): (String, Uuid) =
            sqlx::query_as("select kind, parent_id from resources where id = $1")
                .bind(subnet_id)
                .fetch_one(pool)
                .await
                .expect("read subnet");
        assert_eq!(sub_kind, "subnet");
        assert_eq!(sub_parent, vpc_id);

        // Both belong to the project.
        let (proj,): (Uuid,) = sqlx::query_as("select project_id from resources where id = $1")
            .bind(vpc_id)
            .fetch_one(pool)
            .await
            .expect("read vpc project");
        assert_eq!(proj, project_id);
        let (proj,): (Uuid,) = sqlx::query_as("select project_id from resources where id = $1")
            .bind(subnet_id)
            .fetch_one(pool)
            .await
            .expect("read subnet project");
        assert_eq!(proj, project_id);
    }

    #[tokio::test]
    async fn create_default_resources_is_idempotent() {
        let Some((_test, db)) = test_db().await else {
            return;
        };
        let pool = db.pool();
        let project_id = insert_project(pool, "test-project-2").await;
        let queue = crate::queue::Queue::new(pool);
        let now = now();

        let (v1, s1) = create_default_resources(pool, &queue, project_id, now)
            .await
            .expect("first create");
        let (v2, s2) = create_default_resources(pool, &queue, project_id, now)
            .await
            .expect("second create");

        assert_eq!(v1, v2, "same VPC id on re-create (ARC-03)");
        assert_eq!(s1, s2, "same subnet id on re-create (ARC-03)");

        // Only one VPC and one subnet exist for the project.
        let (count,): (i64,) = sqlx::query_as(
            "select count(*) from resources where project_id = $1 and kind = 'vpc' and name = $2",
        )
        .bind(project_id)
        .bind(DEFAULT_VPC_NAME)
        .fetch_one(pool)
        .await
        .expect("count vpcs");
        assert_eq!(count, 1, "exactly one default VPC");
        let (count,): (i64,) = sqlx::query_as(
            "select count(*) from resources where project_id = $1 and kind = 'subnet' and name = $2",
        )
        .bind(project_id)
        .bind(DEFAULT_SUBNET_NAME)
        .fetch_one(pool)
        .await
        .expect("count subnets");
        assert_eq!(count, 1, "exactly one default subnet");
    }

    #[tokio::test]
    async fn cascade_delete_project_removes_all_resources() {
        let Some((_test, db)) = test_db().await else {
            return;
        };
        let pool = db.pool();
        let project_id = insert_project(pool, "test-project-delete").await;
        let now = now();

        // Create default VPC + subnet (no queue needed for the delete test).
        let (vpc_id, subnet_id) =
            create_default_resources(pool, &crate::queue::Queue::new(pool), project_id, now)
                .await
                .expect("create default resources");

        // Add a VM holding a VMID to test VMID release.
        let vm_id = ResourceId::new().as_uuid();
        sqlx::query(
            "insert into resources (id, project_id, kind, name, parent_id, generation, observed_generation, created_at, updated_at)
             values ($1, $2, 'vm', $3, null, 1, 0, $4, $4)",
        )
        .bind(vm_id)
        .bind(project_id)
        .bind("test-vm")
        .bind(now)
        .execute(pool)
        .await
        .expect("insert vm resource");
        sqlx::query(
            "insert into virtual_machines (id, kind, vmid, power_state, vcpu, memory_mib, boot_disk_gib, cpu_limit, cpu_units, login_user)
             values ($1, 'vm', 10000, 'provisioning', 1, 1024, 20, 100, 1, 'nephos')",
        )
        .bind(vm_id)
        .execute(pool)
        .await
        .expect("insert virtual machine");
        sqlx::query("insert into vmids (vmid, purpose) values (10000, 'vm')")
            .execute(pool)
            .await
            .expect("insert vmid");

        // Mark the project as deleting.
        sqlx::query("update projects set deleting_at = now() where id = $1")
            .bind(project_id)
            .execute(pool)
            .await
            .expect("mark deleting");

        cascade_delete_project(pool, project_id)
            .await
            .expect("cascade delete");

        // All project resources gone.
        let (count,): (i64,) =
            sqlx::query_as("select count(*) from resources where project_id = $1")
                .bind(project_id)
                .fetch_one(pool)
                .await
                .expect("count resources");
        assert_eq!(count, 0, "no resources remain after cascade delete");

        // VPC and VM resource rows gone.
        for id in [vpc_id, subnet_id, vm_id] {
            let (exists,): (bool,) =
                sqlx::query_as("select exists(select 1 from resources where id = $1)")
                    .bind(id)
                    .fetch_one(pool)
                    .await
                    .expect("check resource exists");
            assert!(!exists, "resource {id} removed");
        }

        // VMID released.
        let (held,): (bool,) =
            sqlx::query_as("select exists(select 1 from vmids where vmid = 10000)")
                .fetch_one(pool)
                .await
                .expect("check vmid");
        assert!(!held, "VMID released after cascade delete");
    }

    #[tokio::test]
    async fn cascade_delete_project_is_idempotent() {
        let Some((_test, db)) = test_db().await else {
            return;
        };
        let pool = db.pool();
        let project_id = insert_project(pool, "test-project-idempotent").await;
        let now = now();

        let (_v, _s) =
            create_default_resources(pool, &crate::queue::Queue::new(pool), project_id, now)
                .await
                .expect("create default resources");

        cascade_delete_project(pool, project_id)
            .await
            .expect("first cascade delete");
        cascade_delete_project(pool, project_id)
            .await
            .expect("second cascade delete is a no-op");

        let (count,): (i64,) =
            sqlx::query_as("select count(*) from resources where project_id = $1")
                .bind(project_id)
                .fetch_one(pool)
                .await
                .expect("count resources");
        assert_eq!(count, 0, "no resources remain after idempotent cascade");
    }
}
