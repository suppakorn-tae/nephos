//! Templates (IMG-10, IMG-11, IMG-21, issue #38): one template per build on
//! shared storage, trimming of old builds, and the per-host cache.
//!
//! * [`make_build_template`] turns a downloaded image into a template VM whose
//!   disk lives once on shared storage, so any host can full-clone it (IMG-11).
//! * [`trim_release`] keeps the last N builds of a release (IMG-10, N from
//!   `keep_builds`, never hard-coded) and never removes a build a VM or a
//!   host cache still uses.
//! * [`refresh_host_cache`] keeps one template per distro on a host: the
//!   newest Full build of the newest release, replaced when a newer one
//!   arrives (IMG-21).
//!
//! The VMID of every template is allocated by the database and stored before
//! Proxmox is asked (ARC-03); every step is safe to run twice.

#[cfg(test)]
mod tests;

use std::time::Duration;

use pve_client::CloneRequest;
use sqlx::{FromRow, PgPool};
use uuid::Uuid;

use crate::builds::TestResult;
use crate::download::{Error, ImageOps, ImportVm, Result};

/// The global default for builds kept per release when neither the release
/// nor its source says otherwise (IMG-10; also `settings['image.keep_builds']`).
pub const DEFAULT_KEEP_BUILDS: i32 = 3;

/// Where the shared copy lives, and how long a Proxmox task may take.
#[derive(Debug, Clone)]
pub struct SharedStorage {
    /// A node that can reach the storage.
    pub node: String,
    /// The shared storage ID (home lab: `backup-nfs`).
    pub storage: String,
    /// The lowest VMID the allocation may hand out (ISO-01).
    pub vmid_min: i32,
    /// How long one task may run.
    pub task_timeout: Duration,
}

fn to_vmid(vmid: i32) -> Result<u32> {
    u32::try_from(vmid).map_err(|_| Error::BadVmid(vmid))
}

async fn finish(ops: &dyn ImageOps, upid: Option<pve_client::Upid>, t: Duration) -> Result<()> {
    if let Some(upid) = upid {
        ops.wait_task(&upid, t).await?;
    }
    Ok(())
}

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
        finish(
            ops,
            ops.create_vm_from_import(&spec).await?,
            shared.task_timeout,
        )
        .await?;
        // the database says this create is open for `token`: the tag step
        // checks the VM carries exactly that token before it tags anything
        ops.finish_create(vmid, token).await?;
        mark_created(pool, build_id).await?;
    }
    finish(ops, ops.make_template(vmid).await?, shared.task_timeout).await?;
    Ok(vmid)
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

/// Allocates a VMID and stores it on the build; when another run stored one
/// first, that one wins and ours goes back.
async fn claim_template_vmid(pool: &PgPool, build_id: Uuid, min: i32) -> Result<i32> {
    let vmid = nephos_ipam::allocate_vmid(pool, nephos_ipam::VmidPurpose::Template, min).await?;
    let done = sqlx::query(
        "update image_builds set template_vmid = $2 where id = $1 and template_vmid is null",
    )
    .bind(build_id)
    .bind(vmid)
    .execute(pool)
    .await?;
    if done.rows_affected() == 1 {
        return Ok(vmid);
    }
    let _ = nephos_ipam::release_vmid(pool, vmid).await;
    Ok(
        sqlx::query_scalar("select template_vmid from image_builds where id = $1")
            .bind(build_id)
            .fetch_one(pool)
            .await?,
    )
}

/// One build as the trimming rule sees it.
#[derive(Debug, Clone, FromRow, PartialEq, Eq)]
pub struct TrimCandidate {
    /// The build.
    pub id: Uuid,
    /// Its test label.
    pub test_result: TestResult,
    /// A VM pins it, or a host cache was made from it: never removed.
    pub in_use: bool,
}

/// Decides which builds go, newest first in `builds`. Pure.
///
/// The newest `keep` builds that boot (Full or Basic) stay; older ones and
/// failed ones go. A build still being tested (pending) stays, and a build in
/// use (a VM pins it, or a host cache holds it) is never chosen.
#[must_use]
pub fn plan_trim(builds: &[TrimCandidate], keep: usize) -> Vec<Uuid> {
    let mut kept = 0;
    let mut remove = Vec::new();
    for b in builds {
        let go = match b.test_result {
            TestResult::Pending => false,
            TestResult::Failed => true,
            TestResult::Full | TestResult::Basic => {
                kept += 1;
                kept > keep
            }
        };
        if go && !b.in_use {
            remove.push(b.id);
        }
    }
    remove
}

/// How many builds this release keeps: its own setting, else its source's,
/// else `settings['image.keep_builds']`, else [`DEFAULT_KEEP_BUILDS`].
pub async fn keep_builds(pool: &PgPool, release_id: Uuid) -> Result<usize> {
    let n: i32 = sqlx::query_scalar(
        "select coalesce(r.keep_builds::int, s.keep_builds::int, \
                (select case when jsonb_typeof(value) = 'number' then (value #>> '{}')::numeric::int end \
                   from settings where key = 'image.keep_builds'), $2) \
         from image_releases r left join image_sources s on s.id = r.source_id \
         where r.id = $1",
    )
    .bind(release_id)
    .bind(DEFAULT_KEEP_BUILDS)
    .fetch_one(pool)
    .await?;
    Ok(usize::try_from(n.max(1)).unwrap_or(1))
}

/// Removes the builds of a release beyond the keep count (IMG-10) and returns
/// their ids. Per build: delete the template VM, delete the shared volume,
/// then mark the row removed and free its VMID — in that order, so a retry
/// after a crash finds the rest still to do.
pub async fn trim_release(
    pool: &PgPool,
    ops: &dyn ImageOps,
    shared: &SharedStorage,
    release_id: Uuid,
) -> Result<Vec<Uuid>> {
    let keep = keep_builds(pool, release_id).await?;
    let builds: Vec<TrimCandidate> = sqlx::query_as(
        "select b.id, b.test_result, \
                (exists (select 1 from virtual_machines v where v.image_build_id = b.id) \
                 or exists (select 1 from host_image_cache c where c.build_id = b.id)) as in_use \
         from image_builds b where b.release_id = $1 and b.removed_at is null \
         order by b.pulled_at desc, b.id desc",
    )
    .bind(release_id)
    .fetch_all(pool)
    .await?;
    let doomed = plan_trim(&builds, keep);
    for id in &doomed {
        remove_build(pool, ops, shared, *id).await?;
    }
    Ok(doomed)
}

async fn remove_build(
    pool: &PgPool,
    ops: &dyn ImageOps,
    shared: &SharedStorage,
    id: Uuid,
) -> Result<()> {
    let (vmid, volid): (Option<i32>, Option<String>) =
        sqlx::query_as("select template_vmid, nas_volid from image_builds where id = $1")
            .bind(id)
            .fetch_one(pool)
            .await?;
    if let Some(vmid) = vmid {
        finish(
            ops,
            ops.delete_vm(to_vmid(vmid)?).await?,
            shared.task_timeout,
        )
        .await?;
    }
    if let Some(volid) = volid {
        let gone = ops
            .delete_volume(&shared.node, &shared.storage, &volid)
            .await?;
        finish(ops, gone, shared.task_timeout).await?;
    }
    sqlx::query(
        "update image_builds set removed_at = coalesce(removed_at, now()), \
                template_vmid = null, nas_volid = null where id = $1",
    )
    .bind(id)
    .execute(pool)
    .await?;
    if let Some(vmid) = vmid {
        let _ = nephos_ipam::release_vmid(pool, vmid).await;
    }
    Ok(())
}

/// A host and the local storage its cache lives on.
#[derive(Debug, Clone)]
pub struct HostTarget {
    /// The host row.
    pub host_id: Uuid,
    /// The Proxmox node name of the host.
    pub node: String,
    /// The local storage ID on that node.
    pub storage: String,
    /// The `host_storages` row of that storage.
    pub storage_id: Uuid,
}

/// What a cache refresh did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CacheOutcome {
    /// The cache already holds the newest build.
    Unchanged,
    /// The newest build was cloned to the host as this template VMID.
    Cached {
        /// The build now cached.
        build_id: Uuid,
        /// The cache template's VMID.
        vmid: u32,
    },
    /// The distro has no Full build to cache yet.
    NothingToCache,
}

#[derive(FromRow)]
struct Newest {
    release: String,
    build_id: Uuid,
    template_vmid: i32,
}

/// Dotted numeric sort key of a release (`24.04` > `22.04`, `13` > `9`).
fn version_key(release: &str) -> Vec<u64> {
    release.split('.').map(|p| p.parse().unwrap_or(0)).collect()
}

/// Makes the host cache hold the newest Full build of the newest release of
/// `distro` (IMG-21), replacing an older cached copy.
///
/// The clone is made first and the cache row moves to it afterwards, so a VM
/// create never finds the cache missing; the replaced template is deleted
/// last. A failure after the clone removes the half-made copy.
pub async fn refresh_host_cache(
    pool: &PgPool,
    ops: &dyn ImageOps,
    shared: &SharedStorage,
    host: &HostTarget,
    distro: &str,
) -> Result<CacheOutcome> {
    let newest: Vec<Newest> = sqlx::query_as(
        "select r.release, b.id as build_id, b.template_vmid \
         from image_builds b join image_releases r on r.id = b.release_id \
         where r.distro = $1 and r.offered and b.test_result = 'full' \
           and b.removed_at is null and b.template_vmid is not null \
         order by b.pulled_at desc, b.id desc",
    )
    .bind(distro)
    .fetch_all(pool)
    .await?;
    let Some(best) = newest.iter().map(|n| version_key(&n.release)).max() else {
        return Ok(CacheOutcome::NothingToCache);
    };
    let Some(target) = newest.iter().find(|n| version_key(&n.release) == best) else {
        return Ok(CacheOutcome::NothingToCache);
    };
    let old: Option<(Uuid, i32)> = sqlx::query_as(
        "select build_id, template_vmid from host_image_cache where host_id = $1 and distro = $2",
    )
    .bind(host.host_id)
    .bind(distro)
    .fetch_optional(pool)
    .await?;
    if old.is_some_and(|(build, _)| build == target.build_id) {
        return Ok(CacheOutcome::Unchanged);
    }
    let new_vmid =
        nephos_ipam::allocate_vmid(pool, nephos_ipam::VmidPurpose::Cache, shared.vmid_min).await?;
    let vmid = to_vmid(new_vmid)?;
    if let Err(e) = build_cache_copy(ops, shared, host, distro, target, vmid).await {
        if let Ok(Some(upid)) = ops.delete_vm(vmid).await {
            let _ = ops.wait_task(&upid, shared.task_timeout).await;
        }
        let _ = nephos_ipam::release_vmid(pool, new_vmid).await;
        return Err(e);
    }
    sqlx::query(
        "insert into host_image_cache (host_id, distro, build_id, template_vmid, storage_id) \
         values ($1, $2, $3, $4, $5) \
         on conflict (host_id, distro) do update set build_id = excluded.build_id, \
             template_vmid = excluded.template_vmid, storage_id = excluded.storage_id, \
             cached_at = now()",
    )
    .bind(host.host_id)
    .bind(distro)
    .bind(target.build_id)
    .bind(new_vmid)
    .bind(host.storage_id)
    .execute(pool)
    .await?;
    if let Some((_, old_vmid)) = old {
        finish(
            ops,
            ops.delete_vm(to_vmid(old_vmid)?).await?,
            shared.task_timeout,
        )
        .await?;
        let _ = nephos_ipam::release_vmid(pool, old_vmid).await;
    }
    Ok(CacheOutcome::Cached {
        build_id: target.build_id,
        vmid,
    })
}

async fn build_cache_copy(
    ops: &dyn ImageOps,
    shared: &SharedStorage,
    host: &HostTarget,
    distro: &str,
    target: &Newest,
    vmid: u32,
) -> Result<()> {
    let req = CloneRequest {
        source_vmid: to_vmid(target.template_vmid)?,
        new_vmid: vmid,
        name: Some(format!("nephos-cache-{distro}-{vmid}")),
        target_node: Some(host.node.clone()),
        storage: Some(host.storage.clone()),
    };
    finish(ops, ops.clone_vm(&req).await?, shared.task_timeout).await?;
    finish(ops, ops.make_template(vmid).await?, shared.task_timeout).await
}
