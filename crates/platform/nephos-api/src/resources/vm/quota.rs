//! Project quota re-check inside the write transaction (CAP-01).

use nephos_prov_vm::VmSpec;
use sqlx::PgConnection;
use uuid::Uuid;

use super::super::spec::{SpecError, invalid};

/// The values a create or a resize adds to the project's used totals.
pub(super) struct Usage {
    /// vCPUs the new or resized VM has.
    pub vcpu: i64,
    /// Memory of the new or resized VM, in MiB.
    pub memory_mib: i64,
    /// Boot disk of the new or resized VM, in GiB.
    pub disk_gib: i64,
}

impl Usage {
    /// The whole spec as usage. Values past `i64` clamp to the maximum; the
    /// column binds refuse them anyway.
    pub(super) fn of(spec: &VmSpec) -> Self {
        Self {
            vcpu: i64::from(spec.vcpu),
            memory_mib: i64::try_from(spec.memory_mib).unwrap_or(i64::MAX),
            disk_gib: i64::try_from(spec.boot_disk_gib).unwrap_or(i64::MAX),
        }
    }
}

/// Locks the project's `project_quotas` row and checks that adding `delta`
/// keeps vCPU, memory and disk within it. No quota row = unlimited.
///
/// `validate` runs before the transaction, so two concurrent creates or
/// resizes can both pass it; the `for update` lock here serialises them:
/// the second waits for the first to commit and then sees its VM in the
/// used totals (issue #202). `resource_id` is excluded from the totals, so
/// an update counts the new values, not new minus old.
pub(super) async fn enforce(
    conn: &mut PgConnection,
    resource_id: Uuid,
    delta: Usage,
) -> Result<(), SpecError> {
    // 1. The project of the resource whose row this transaction owns.
    let project_id: Option<Uuid> =
        sqlx::query_scalar("select project_id from resources where id = $1")
            .bind(resource_id)
            .fetch_optional(&mut *conn)
            .await?;
    let Some(project_id) = project_id else {
        return Err(SpecError::Database(sqlx::Error::RowNotFound));
    };

    // 2. The quota row, locked: concurrent creates/resizes in one project
    //    queue here until the running transaction commits or rolls back.
    let quota: Option<(Option<i32>, Option<i64>, Option<i32>)> = sqlx::query_as(
        "select max_vcpu, max_memory_mib, max_disk_gib from project_quotas \
         where project_id = $1 for update",
    )
    .bind(project_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((max_vcpu, max_memory_mib, max_disk_gib)) = quota else {
        return Ok(());
    };

    // 3. The used totals of the project's other VMs, the same join as the
    //    provider's `quota()` (lib.rs), minus this VM.
    let (used_vcpu, used_memory_mib, used_disk_gib): (i64, i64, i64) = sqlx::query_as(
        "select coalesce(sum(v.vcpu::bigint), 0)::bigint, \
                coalesce(sum(v.memory_mib::bigint), 0)::bigint, \
                coalesce(sum(v.boot_disk_gib::bigint), 0)::bigint \
         from resources r \
         join virtual_machines v on v.id = r.id \
         where r.project_id = $1 and r.kind = 'vm' and r.deleting_at is null \
             and r.id <> $2",
    )
    .bind(project_id)
    .bind(resource_id)
    .fetch_one(&mut *conn)
    .await?;

    // 4. Same reasons and hints as `VmProvider::validate_spec`, so the user
    //    sees one wording whether the check ran early or under the lock.
    if let Some(max) = max_vcpu
        && used_vcpu.saturating_add(delta.vcpu) > i64::from(max)
    {
        return Err(invalid(
            "the project's vCPU quota would be exceeded",
            "free vCPUs or raise the quota",
        ));
    }
    if let Some(max) = max_memory_mib
        && used_memory_mib.saturating_add(delta.memory_mib) > max
    {
        return Err(invalid(
            "the project's memory quota would be exceeded",
            "free memory or raise the quota",
        ));
    }
    if let Some(max) = max_disk_gib
        && used_disk_gib.saturating_add(delta.disk_gib) > i64::from(max)
    {
        return Err(invalid(
            "the project's disk quota would be exceeded",
            "free disk or raise the quota",
        ));
    }
    Ok(())
}
