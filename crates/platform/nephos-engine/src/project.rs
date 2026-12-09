//! Project lifecycle: default VPC + subnet on create; on delete, provider
//! teardown of every resource, then a finalize job.
//!
//! Project is not (yet) part of the closed [`Kind`](nephos_core::kinds::Kind)
//! set, so its lifecycle is managed here instead of through a provider. On
//! delete, [`request_delete`] asks the engine to delete every top-level
//! resource through its provider (children first, ARC-08), and the finalize
//! job runs [`cascade_delete_project`] once none is left (all idempotent).

use nephos_core::ids::ResourceId;
use sqlx::{PgConnection, PgPool};
use time::OffsetDateTime;
use uuid::Uuid;

mod cascade;
mod error;
mod teardown;
pub use self::cascade::cascade_delete_project;
pub use self::error::{Error, Result};
pub use self::teardown::*;

/// Name of the project's first (default) VPC.
const DEFAULT_VPC_NAME: &str = "default-vpc";
/// Name of the project's first (default) subnet.
const DEFAULT_SUBNET_NAME: &str = "default-subnet";

/// Creates or adopts the default VPC and its subnet and queues reconciliation.
/// The project lock keeps both resources and jobs on the same side of teardown.
pub async fn create_default_resources(
    pool: &PgPool,
    queue: &crate::queue::Queue,
    project_id: Uuid,
    now: OffsetDateTime,
) -> Result<(Uuid, Uuid)> {
    let mut tx = pool.begin().await?;
    nephos_store::projects::lock_for_resource_write(&mut tx, project_id).await?;
    let vpc_id =
        find_or_create_default(&mut tx, project_id, "vpc", DEFAULT_VPC_NAME, None, now).await?;
    let subnet_id = find_or_create_default(
        &mut tx,
        project_id,
        "subnet",
        DEFAULT_SUBNET_NAME,
        Some(vpc_id),
        now,
    )
    .await?;

    let inserted = sqlx::query(
        "insert into jobs (job_type, dedupe_key, resource_id)
         values ('reconcile', $1, $2), ('reconcile', $3, $4)
         on conflict (dedupe_key) do nothing",
    )
    .bind(format!("reconcile:vpc:{vpc_id}"))
    .bind(vpc_id)
    .bind(format!("reconcile:subnet:{subnet_id}"))
    .bind(subnet_id)
    .execute(&mut *tx)
    .await?;
    if inserted.rows_affected() > 0 {
        sqlx::query("select pg_notify($1, '')")
            .bind(queue.channel())
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok((vpc_id, subnet_id))
}

/// Adopt a default that already exists, including one created by a concurrent seed.
async fn find_or_create_default(
    conn: &mut PgConnection,
    project_id: Uuid,
    kind: &str,
    name: &str,
    parent: Option<Uuid>,
    now: OffsetDateTime,
) -> Result<Uuid> {
    loop {
        if let Some(id) = sqlx::query_scalar(
            "select id from resources where project_id = $1 and kind = $2 and name = $3
             for key share",
        )
        .bind(project_id)
        .bind(kind)
        .bind(name)
        .fetch_optional(&mut *conn)
        .await?
        {
            return Ok(id);
        }
        if let Some(id) = sqlx::query_scalar(
            "insert into resources
             (id, project_id, kind, name, parent_id, generation, observed_generation, created_at, updated_at)
             values ($1, $2, $3, $4, $5, 1, 0, $6, $6)
             on conflict (project_id, kind, name) do nothing returning id",
        )
        .bind(ResourceId::new().as_uuid())
        .bind(project_id)
        .bind(kind)
        .bind(name)
        .bind(parent)
        .bind(now)
        .fetch_optional(&mut *conn)
        .await?
        {
            return Ok(id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nephos_store::{Database, TestDatabase};

    /// A migrated test database, or `None` when no test server is reachable.
    pub(super) async fn test_db() -> Option<(TestDatabase, Database)> {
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
    pub(super) async fn insert_project(pool: &sqlx::PgPool, name: &str) -> Uuid {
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
