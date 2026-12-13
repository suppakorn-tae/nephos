//! VMID allocation, release and the orphan reaper (ISO-01).

use sqlx::PgPool;

use crate::{DEFAULT_VMID_MIN, Error, MAX_ATTEMPTS, Result, VmidPurpose, lost_fk, lost_race};

/// The insert every allocation attempt runs; shared by [`allocate_vmid`] and
/// [`allocate_vmid_in`].
const ALLOCATE_VMID_SQL: &str = "insert into vmids (vmid, purpose) \
             select c, $2::vmid_purpose \
               from (select $1::int as c union all select vmid + 1 from vmids where vmid >= $1) as t \
              where not exists (select 1 from vmids x where x.vmid = t.c) \
              order by c limit 1 \
             returning vmid";

/// Allocates the lowest free VMID at or above `min` (ISO-01). `min` below
/// [`DEFAULT_VMID_MIN`] is refused so Nephos never touches VMIDs under 10000. The table has
/// no owner column, so the caller must store the result on its own row
/// (`virtual_machines.vmid`, `vpc_gateways.ct_vmid`) before using it, and
/// reuse that stored value on a retry rather than allocating again.
pub async fn allocate_vmid(pool: &PgPool, purpose: VmidPurpose, min: i32) -> Result<i32> {
    if min < DEFAULT_VMID_MIN {
        return Err(Error::InvalidVmidMin(min));
    }
    for _ in 0..MAX_ATTEMPTS {
        let inserted = sqlx::query_scalar::<_, i32>(ALLOCATE_VMID_SQL)
            .bind(min)
            .bind(purpose.as_str())
            .fetch_one(pool)
            .await;
        match inserted {
            Ok(vmid) => return Ok(vmid),
            Err(e) if lost_race(&e, "vmids") => {}
            Err(e) => return Err(e.into()),
        }
    }
    Err(Error::Contended("vmids"))
}

/// [`allocate_vmid`] on a caller-owned transaction (pass `&mut *tx`): the
/// VMID row commits or rolls back with the caller's other writes. Each
/// attempt runs in a savepoint, so losing the race for a number (unique
/// violation) does not abort the caller's transaction.
pub async fn allocate_vmid_in(
    conn: &mut sqlx::PgConnection,
    purpose: VmidPurpose,
    min: i32,
) -> Result<i32> {
    if min < DEFAULT_VMID_MIN {
        return Err(Error::InvalidVmidMin(min));
    }
    for _ in 0..MAX_ATTEMPTS {
        sqlx::query("savepoint nephos_vmid")
            .execute(&mut *conn)
            .await?;
        let inserted = sqlx::query_scalar::<_, i32>(ALLOCATE_VMID_SQL)
            .bind(min)
            .bind(purpose.as_str())
            .fetch_one(&mut *conn)
            .await;
        match inserted {
            Ok(vmid) => {
                sqlx::query("release savepoint nephos_vmid")
                    .execute(&mut *conn)
                    .await?;
                return Ok(vmid);
            }
            // A concurrent transaction inserted the same number: roll the
            // attempt back to the savepoint and pick again, leaving the
            // caller's transaction usable.
            Err(e) if lost_race(&e, "vmids") => {
                sqlx::query("rollback to savepoint nephos_vmid")
                    .execute(&mut *conn)
                    .await?;
            }
            // Any other error: the attempt is undone, the caller's
            // transaction stays usable, and the error is reported.
            Err(e) => {
                sqlx::query("rollback to savepoint nephos_vmid")
                    .execute(&mut *conn)
                    .await?;
                return Err(e.into());
            }
        }
    }
    Err(Error::Contended("vmids"))
}

/// Frees a VMID. Returns whether it was allocated. Refused by the database
/// while a VM or gateway still references it.
pub async fn release_vmid(pool: &PgPool, vmid: i32) -> Result<bool> {
    let mut conn = pool.acquire().await?;
    release_vmid_in(&mut conn, vmid).await
}

/// [`release_vmid`] on a caller-owned connection or transaction (pass
/// `&mut *tx`), so the release commits or rolls back with the caller's other
/// writes. The one place the `vmids` delete lives.
pub async fn release_vmid_in(conn: &mut sqlx::PgConnection, vmid: i32) -> Result<bool> {
    let done = sqlx::query("delete from vmids where vmid = $1")
        .bind(vmid)
        .execute(conn)
        .await?;
    Ok(done.rows_affected() > 0)
}

/// Takes back leaked VMIDs: no `virtual_machines`, `vpc_gateways` (current or stale),
/// `image_builds`, `host_image_cache` or `quarantined_vmids` row references them, and their
/// `allocated_at` is at least `grace_minutes` in the past, so a caller that
/// just allocated one and is about to write its own row is not cut off
/// (a crash between the two leaks one integer, and with no owner column this
/// is the only way it comes back). Referenced VMIDs are never touched — the
/// `on delete restrict` foreign keys refuse such a delete as a backstop.
/// Volume VMIDs require explicit release because they can back independent
/// disks without a referencing row.
/// Returns how many VMIDs were reaped.
pub async fn reap_orphan_vmid(pool: &PgPool, grace_minutes: i32) -> Result<u64> {
    if grace_minutes < 0 {
        return Err(Error::InvalidVmidGrace(grace_minutes));
    }
    for _ in 0..MAX_ATTEMPTS {
        let done = sqlx::query(
            "delete from vmids v \
             where v.allocated_at < now() - make_interval(mins => $1) \
               and v.purpose <> 'volume' \
               and not exists (select 1 from virtual_machines m where m.vmid = v.vmid) \
               and not exists (select 1 from vpc_gateways g where g.ct_vmid = v.vmid) \
               and not exists (select 1 from vpc_gateways g where g.stale_ct_vmid = v.vmid) \
               and not exists (select 1 from image_builds b where b.template_vmid = v.vmid) \
               and not exists (select 1 from image_builds b where b.import_test_vmid = v.vmid) \
               and not exists (select 1 from host_image_cache c where c.template_vmid = v.vmid) \
               and not exists (select 1 from quarantined_vmids q where q.vmid = v.vmid)",
        )
        .bind(grace_minutes)
        .execute(pool)
        .await;
        match done {
            Ok(rows) => return Ok(rows.rows_affected()),
            // A referencing row committed between the row-level check and
            // the delete; the statement re-checks every row, so retrying is
            // safe.
            Err(e) if lost_fk(&e) => {}
            Err(e) => return Err(e.into()),
        }
    }
    Err(Error::Contended("orphan vmids"))
}
