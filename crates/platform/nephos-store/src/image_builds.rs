//! Lookups over `image_builds` that more than one crate needs.
//!
//! [`latest_build_for`] answers "what would a rebuild reinstall from?" for the
//! API (the VM rebuild route and the VM detail view, IMG-12).

use sqlx::PgExecutor;
use uuid::Uuid;

/// The newest build a Virtual Machine pinned to `build_id` can be rebuilt
/// from, as `(build id, serial)`.
///
/// It is the newest build (`pulled_at` desc, then `id` desc) of the same
/// release as `build_id` that passed its tests (`test_result` is `full` or
/// `basic`), is not trimmed (`removed_at` is null) and has a ready template:
/// `template_created_at` is set and `template_vmid` or `nas_volid` names it.
/// Builds of other releases (another distro version) are never used. `build_id`
/// itself qualifies when it is the newest, so the answer can be the build the
/// machine already runs. `None` when `build_id` is unknown or nothing
/// qualifies.
pub async fn latest_build_for<'e>(
    db: impl PgExecutor<'e>,
    build_id: Uuid,
) -> sqlx::Result<Option<(Uuid, String)>> {
    sqlx::query_as(
        "select b.id, b.serial from image_builds b \
         where b.release_id = (select release_id from image_builds where id = $1) \
           and b.test_result in ('full', 'basic') \
           and b.removed_at is null \
           and b.template_created_at is not null \
           and (b.template_vmid is not null or b.nas_volid is not null) \
         order by b.pulled_at desc, b.id desc limit 1",
    )
    .bind(build_id)
    .fetch_optional(db)
    .await
}

#[cfg(test)]
#[path = "image_builds_tests.rs"]
mod tests;
