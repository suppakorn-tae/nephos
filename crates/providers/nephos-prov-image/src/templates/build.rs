//! Creates and recovers the shared Proxmox template for one downloaded build.

use sqlx::{FromRow, PgConnection, PgPool};
use uuid::Uuid;

use super::{SharedStorage, finish, to_vmid};
use crate::download::{Error, ImageOps, ImportVm, Result};

#[derive(FromRow)]
struct BuildRow {
    template_vmid: Option<i32>,
    nas_volid: Option<String>,
    serial: String,
    distro: String,
}

/// Makes the template of a downloaded build and returns its VMID.
///
/// The VMID and a random create token are stored on the build before the VM
/// exists, so a retry reuses them instead of allocating more. The VM is made
/// in the Nephos pool without tags (a pool-scoped token cannot set tags at
/// create), with the token in its description; then it is tagged, and only
/// then does the database say the create is done. A run that died in between
/// finds the open create, and the token proves the untagged VM is ours.
/// Creating a VM that exists, and turning a template into a template, are
/// no-ops.
pub async fn make_build_template(
    pool: &PgPool,
    ops: &dyn ImageOps,
    shared: &SharedStorage,
    build_id: Uuid,
) -> Result<u32> {
    make_build_template_if_writable(pool, ops, shared, build_id, &|| true).await
}

pub(crate) async fn make_build_template_if_writable(
    pool: &PgPool,
    ops: &dyn ImageOps,
    shared: &SharedStorage,
    build_id: Uuid,
    writes_enabled: &impl Fn() -> bool,
) -> Result<u32> {
    let row: BuildRow = sqlx::query_as(
        "select b.template_vmid, b.nas_volid, b.serial, r.distro \
         from image_builds b join image_releases r on r.id = b.release_id \
         where b.id = $1 and b.removed_at is null",
    )
    .bind(build_id)
    .fetch_one(pool)
    .await?;
    let Some(import_volid) = row.nas_volid else {
        return Err(Error::NoImage);
    };
    let vmid = match row.template_vmid {
        Some(v) => v,
        None => claim_template_vmid(pool, build_id, shared.vmid_min).await?,
    };
    let vmid = to_vmid(vmid)?;
    let (token, created) = claim_create_token(pool, build_id).await?;
    if !created && ops.nephos_vm_exists(vmid).await? {
        // a complete Nephos template that predates the create token (rows from
        // before migration 0006, IMG-08), or a run that died after tagging
        // and before marking: nothing to create or recover
        mark_created(pool, build_id).await?;
    } else if !created {
        let spec = ImportVm {
            vmid,
            name: format!("nephos-{}-{}", row.distro, row.serial),
            node: shared.node.clone(),
            storage: shared.storage.clone(),
            import_volid,
            create_token: token,
        };
        require_writes(writes_enabled)?;
        finish(
            ops,
            ops.create_vm_from_import(&spec).await?,
            shared.task_timeout,
        )
        .await?;
        // the database says this create is open for `token`: the tag step
        // checks the VM carries exactly that token before it tags anything
        require_writes(writes_enabled)?;
        ops.finish_create(vmid, token).await?;
        mark_created(pool, build_id).await?;
    }
    require_writes(writes_enabled)?;
    finish(ops, ops.make_template(vmid).await?, shared.task_timeout).await?;
    Ok(vmid)
}

fn require_writes(writes_enabled: &impl Fn() -> bool) -> Result<()> {
    if writes_enabled() {
        Ok(())
    } else {
        Err(Error::ReadOnly)
    }
}

/// Stores a random create token on the build unless it has one, and returns
/// the stored token and whether the create is already done. Writing the token
/// before Proxmox is asked is what makes an interrupted create recognisable.
async fn claim_create_token(pool: &PgPool, build_id: Uuid) -> Result<(Uuid, bool)> {
    let (token, created): (Uuid, bool) = sqlx::query_as(
        "update image_builds \
         set template_create_token = coalesce(template_create_token, $2) \
         where id = $1 \
         returning template_create_token, template_created_at is not null",
    )
    .bind(build_id)
    .bind(Uuid::now_v7())
    .fetch_one(pool)
    .await?;
    Ok((token, created))
}

/// Says the template VM exists and carries the Nephos tag.
async fn mark_created(pool: &PgPool, build_id: Uuid) -> Result<()> {
    sqlx::query(
        "update image_builds set template_created_at = now() \
         where id = $1 and template_created_at is null",
    )
    .bind(build_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Allocates a VMID and stores it on the build in one transaction.
async fn claim_template_vmid(pool: &PgPool, build_id: Uuid, min: i32) -> Result<i32> {
    let mut tx = pool.begin().await?;
    let vmid = claim_template_vmid_in(&mut tx, build_id, min).await?;
    tx.commit().await?;
    Ok(vmid)
}

/// Reserves the stable template VMID in the caller's checkpoint transaction.
pub(crate) async fn claim_template_vmid_in(
    conn: &mut PgConnection,
    build_id: Uuid,
    min: i32,
) -> Result<i32> {
    let current: Option<i32> =
        sqlx::query_scalar("select template_vmid from image_builds where id = $1 for update")
            .bind(build_id)
            .fetch_one(&mut *conn)
            .await?;
    if let Some(vmid) = current {
        return Ok(vmid);
    }
    let vmid = nephos_ipam::allocate_vmid_in(conn, nephos_ipam::VmidPurpose::Template, min).await?;
    sqlx::query("update image_builds set template_vmid = $2 where id = $1")
        .bind(build_id)
        .bind(vmid)
        .execute(conn)
        .await?;
    Ok(vmid)
}
