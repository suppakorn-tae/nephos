//! Which template a build's disk comes from: the same rule for the create
//! clone and the OS-disk rebuild (IMG-12).

use sqlx::PgPool;
use uuid::Uuid;

use crate::error::Result;
use crate::spec::VmStatus;

/// The template of `build` for the VM placed as `status`: the host's cached
/// copy first (fast, local), then the NAS template. Returns the template
/// VMID and the storage the boot disk goes on, which is always the selected
/// host's storage. `None` when the build has no template there, or the VM has
/// no boot storage yet.
pub(crate) async fn template_for_build(
    pool: &PgPool,
    status: &VmStatus,
    build: Uuid,
) -> Result<Option<(u32, String)>> {
    let host_storage: Option<String> =
        sqlx::query_scalar("select pve_storage from host_storages where id = $1")
            .bind(status.boot_storage_id)
            .fetch_optional(pool)
            .await?;
    let cached: Option<i32> = sqlx::query_scalar(
        "select template_vmid from host_image_cache where host_id = $1 and build_id = $2",
    )
    .bind(status.host_id)
    .bind(build)
    .fetch_optional(pool)
    .await?;
    if let Some(template_vmid) = cached {
        return Ok(host_storage.map(|s| (u32::try_from(template_vmid).unwrap_or(0), s)));
    }
    let nas: Option<i32> =
        sqlx::query_scalar("select template_vmid from image_builds where id = $1")
            .bind(build)
            .fetch_optional(pool)
            .await?;
    Ok(nas.and_then(|template_vmid| {
        host_storage.map(|s| (u32::try_from(template_vmid).unwrap_or(0), s))
    }))
}
