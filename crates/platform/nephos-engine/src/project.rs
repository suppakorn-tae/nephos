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
    // Adopt each default resource independently so a retry after partial
    // failure (e.g. VPC committed but subnet insert failed) does not
    // hard-error on the unique(project_id, kind, name) constraint
    // (ARC-03).
    let vpc_id = find_or_create_default_vpc(pool, project_id, now).await?;
    let subnet_id = find_or_create_default_subnet(pool, project_id, vpc_id, now).await?;

    // Enqueue reconcile jobs so the engine provisions the VPC and subnet.
    // Dedupe keys make retries safe (ARC-03). Provisioning failure is
    // surfaced to the caller instead of being silently swallowed.
    queue
        .enqueue(
            &crate::queue::NewJob::new("reconcile", format!("reconcile:vpc:{vpc_id}"))
                .for_resource(vpc_id),
        )
        .await?;
    queue
        .enqueue(
            &crate::queue::NewJob::new("reconcile", format!("reconcile:subnet:{subnet_id}"))
                .for_resource(subnet_id),
        )
        .await?;

    Ok((vpc_id, subnet_id))
}

/// Returns the id of the project's default VPC, inserting it if missing.
async fn find_or_create_default_vpc(
    pool: &PgPool,
    project_id: Uuid,
    now: OffsetDateTime,
) -> Result<Uuid> {
    match existing_default_vpc(pool, project_id).await? {
        Some(id) => Ok(id),
        None => {
            let vpc_id = ResourceId::new();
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
            Ok(vpc_id.as_uuid())
        }
    }
}

/// Returns the id of the project's default subnet, inserting it if missing.
/// The subnet is owned by `vpc_id` (`parent_id = vpc_id`).
async fn find_or_create_default_subnet(
    pool: &PgPool,
    project_id: Uuid,
    vpc_id: Uuid,
    now: OffsetDateTime,
) -> Result<Uuid> {
    match existing_default_subnet(pool, project_id).await? {
        Some(id) => Ok(id),
        None => {
            let subnet_id = ResourceId::new();
            // Subnet resource row: owned by the VPC.
            sqlx::query(
                "insert into resources (id, project_id, kind, name, parent_id, generation, observed_generation, created_at, updated_at)
                 values ($1, $2, 'subnet', $3, $4, 1, 0, $5, $5)",
            )
            .bind(subnet_id.as_uuid())
            .bind(project_id)
            .bind(DEFAULT_SUBNET_NAME)
            .bind(vpc_id)
            .bind(now)
            .execute(pool)
            .await?;
            Ok(subnet_id.as_uuid())
        }
    }
}

/// Returns the id of the project's default VPC, if it already exists.
async fn existing_default_vpc(pool: &PgPool, project_id: Uuid) -> Result<Option<Uuid>> {
    sqlx::query_scalar(
        "select id from resources where project_id = $1 and kind = 'vpc' and name = $2",
    )
    .bind(project_id)
    .bind(DEFAULT_VPC_NAME)
    .fetch_optional(pool)
    .await
    .map_err(Error::Sql)
}

/// Returns the id of the project's default subnet, if it already exists.
async fn existing_default_subnet(pool: &PgPool, project_id: Uuid) -> Result<Option<Uuid>> {
    sqlx::query_scalar(
        "select id from resources where project_id = $1 and kind = 'subnet' and name = $2",
    )
    .bind(project_id)
    .bind(DEFAULT_SUBNET_NAME)
    .fetch_optional(pool)
    .await
    .map_err(Error::Sql)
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
    async fn create_default_resources_adopts_partial_defaults() {
        let Some((_test, db)) = test_db().await else {
            return;
        };
        let pool = db.pool();
        let project_id = insert_project(pool, "test-project-partial").await;
        let queue = crate::queue::Queue::new(pool);
        let now = now();

        // Pre-create only the default VPC, simulating a partial failure after
        // the VPC insert committed but before the subnet insert.
        let preexisting_vpc_id = ResourceId::new().as_uuid();
        sqlx::query(
            "insert into resources (id, project_id, kind, name, parent_id, generation, observed_generation, created_at, updated_at)
             values ($1, $2, 'vpc', $3, null, 1, 0, $4, $4)",
        )
        .bind(preexisting_vpc_id)
        .bind(project_id)
        .bind(DEFAULT_VPC_NAME)
        .bind(now)
        .execute(pool)
        .await
        .expect("insert preexisting vpc");

        let (vpc_id, subnet_id) = create_default_resources(pool, &queue, project_id, now)
            .await
            .expect("create default resources");

        // The existing default VPC is adopted (stable id) and a subnet is
        // created underneath it.
        assert_eq!(
            vpc_id, preexisting_vpc_id,
            "existing default vpc adopted on re-create"
        );
        assert_ne!(
            subnet_id, preexisting_vpc_id,
            "subnet is a distinct resource from the vpc"
        );

        let (sub_kind, sub_parent): (String, Uuid) =
            sqlx::query_as("select kind, parent_id from resources where id = $1")
                .bind(subnet_id)
                .fetch_one(pool)
                .await
                .expect("read subnet");
        assert_eq!(sub_kind, "subnet");
        assert_eq!(sub_parent, vpc_id, "subnet owned by the adopted vpc");

        // Exactly one default VPC and one default subnet after the partial
        // re-create (no duplicates).
        let (count,): (i64,) = sqlx::query_as(
            "select count(*) from resources where project_id = $1 and kind = 'vpc' and name = $2",
        )
        .bind(project_id)
        .bind(DEFAULT_VPC_NAME)
        .fetch_one(pool)
        .await
        .expect("count vpcs");
        assert_eq!(count, 1, "exactly one default VPC after partial re-create");
        let (count,): (i64,) = sqlx::query_as(
            "select count(*) from resources where project_id = $1 and kind = 'subnet' and name = $2",
        )
        .bind(project_id)
        .bind(DEFAULT_SUBNET_NAME)
        .fetch_one(pool)
        .await
        .expect("count subnets");
        assert_eq!(
            count, 1,
            "exactly one default subnet after partial re-create"
        );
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
        // Every NOT NULL FK column must be provisioned first:
        // vpcs/subnets (for subnet_id), image_builds (for image_build_id),
        // storage_classes (for boot_storage_class_id), vmids (for vmid).
        let vrf_vni: i32 = 1000;
        let sdn_zone = "nxa1b2c3";
        let cidr = "10.10.40.0/24";
        let vni: i32 = 1000;
        let vnet_id = "nxa1b2c3";

        // VPC subtype row (FK: vpcs (id, kind) -> resources (id, kind)).
        sqlx::query(
            "insert into vpcs (id, kind, vrf_vni, sdn_zone)
             values ($1, 'vpc', $2, $3)",
        )
        .bind(vpc_id)
        .bind(vrf_vni)
        .bind(sdn_zone)
        .execute(pool)
        .await
        .expect("insert vpcs row");

        // Subnet subtype row (FK: subnets (id, kind) -> resources (id, kind),
        // subnets.vpc_id -> vpcs(id)).
        sqlx::query(
            "insert into subnets (id, kind, vpc_id, cidr, vni, vnet_id)
             values ($1, 'subnet', $2, $3::cidr, $4, $5)",
        )
        .bind(subnet_id)
        .bind(vpc_id)
        .bind(cidr)
        .bind(vni)
        .bind(vnet_id)
        .execute(pool)
        .await
        .expect("insert subnets row");

        let release_id: Uuid = sqlx::query_scalar(
            "insert into image_releases (project_id, distro, release, display_name)
             values ($1, 'debian', '12', 'Debian 12') returning id",
        )
        .bind(project_id)
        .fetch_one(pool)
        .await
        .expect("insert image release");
        let image_build_id: Uuid = sqlx::query_scalar(
            "insert into image_builds (release_id, serial, reason)
             values ($1, '1', 'manual') returning id",
        )
        .bind(release_id)
        .fetch_one(pool)
        .await
        .expect("insert image build");
        let storage_class_id: Uuid = sqlx::query_scalar(
            "insert into storage_classes (name)
             values ('flex') returning id",
        )
        .fetch_one(pool)
        .await
        .expect("insert storage class");
        // VMID must exist before the VM row (FK: virtual_machines.vmid -> vmids(vmid)).
        sqlx::query("insert into vmids (vmid, purpose) values (10000, 'vm')")
            .execute(pool)
            .await
            .expect("insert vmid");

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
            "insert into virtual_machines (id, kind, subnet_id, image_build_id, boot_storage_class_id, vmid, power_state, vcpu, memory_mib, boot_disk_gib, mac_address, login_user)
             values ($1, 'vm', $2, $3, $4, 10000, 'provisioning', 1, 1024, 20, '02:00:00:00:00:01'::macaddr, 'nephos')",
        )
        .bind(vm_id)
        .bind(subnet_id)
        .bind(image_build_id)
        .bind(storage_class_id)
        .execute(pool)
        .await
        .expect("insert virtual machine");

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
