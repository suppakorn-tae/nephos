//! Build store: the `image_builds` table — insert (idempotent), read, the
//! test-boot result, and the create-time build resolution (IMG-09, IMG-17).

use serde_json::Value;
use sqlx::{FromRow, PgPool};
use uuid::Uuid;

use super::model::{BuildUnderTest, ImageBuild, TestResult};

/// Why a build operation did not happen.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The database refused the query.
    #[error("database: {0}")]
    Sql(#[from] sqlx::Error),
    /// No build has this id.
    #[error("no image build has this id")]
    NotFound,
}

/// The result type of the build store.
pub type Result<T> = std::result::Result<T, Error>;

const INSERT_BUILD: &str = "insert into image_builds (release_id, serial, reason, template_vmid, nas_volid) \
     values ($1, $2, $3::build_reason, $4, $5) \
     on conflict (release_id, serial) do update set reason = excluded.reason \
     returning id, release_id, serial, reason::text, test_result, pulled_at";

/// Only a *Full* build may back a new VM (issue #40 / IMG-09): the label is a
/// hard literal, never interpolated, so this string is static and safe.
const LATEST_SELECTABLE_BUILD: &str = "select id, release_id, serial, reason::text, test_result, pulled_at \
     from image_builds \
     where release_id = $1 and removed_at is null and test_result = 'full' \
     order by pulled_at desc limit 1";

/// Adds a build for a release, or returns the existing one when the same
/// serial was already pulled (ARC-03: the download flow may run this twice).
pub async fn insert_build(
    pool: &PgPool,
    release_id: Uuid,
    serial: &str,
    reason: &str,
    template_vmid: Option<i32>,
    nas_volid: Option<&str>,
) -> Result<ImageBuild> {
    let row = sqlx::query(INSERT_BUILD)
        .bind(release_id)
        .bind(serial)
        .bind(reason)
        .bind(template_vmid)
        .bind(nas_volid)
        .fetch_one(pool)
        .await?;
    ImageBuild::from_row(&row).map_err(Error::Sql)
}

/// The row the test boot works from, with its release's distro, or
/// `NotFound`.
pub async fn get_build_for_testing(pool: &PgPool, id: Uuid) -> Result<BuildUnderTest> {
    let row = sqlx::query(
        "select b.id, b.release_id, b.serial, r.distro, b.template_vmid, b.test_result, \
                b.tested_at \
         from image_builds b \
         join image_releases r on r.id = b.release_id \
         where b.id = $1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?
    .ok_or(Error::NotFound)?;
    BuildUnderTest::from_row(&row).map_err(Error::Sql)
}

/// Records the outcome of a test boot: the label, the test time, and the
/// package list the agent read (the security check compares against it,
/// IMG-04). Idempotent: recording the same label twice keeps the same row
/// shape, only the test time moves.
pub async fn record_test_result(
    pool: &PgPool,
    id: Uuid,
    label: TestResult,
    packages: Option<Value>,
) -> Result<()> {
    let done = sqlx::query(
        "update image_builds set test_result = $2::test_result, tested_at = now(), \
                packages = $3 \
         where id = $1",
    )
    .bind(id)
    .bind(label)
    .bind(packages)
    .execute(pool)
    .await?;
    if done.rows_affected() == 1 {
        Ok(())
    } else {
        Err(Error::NotFound)
    }
}

/// The build a new VM gets from this release: the newest non-removed build
/// whose test boot labelled it **Full** (issue #40; IMG-09 — a Basic build
/// never backs a create, and Pending or Failed ones are not built yet).
/// Matches the partial index over
/// `(release_id, pulled_at desc) where removed_at is null and test_result in
/// ('full', 'basic')`, so it stays cheap even with many old builds.
pub async fn latest_selectable_build(
    pool: &PgPool,
    release_id: Uuid,
) -> Result<Option<ImageBuild>> {
    let row = sqlx::query(LATEST_SELECTABLE_BUILD)
        .bind(release_id)
        .fetch_optional(pool)
        .await?;
    match row {
        Some(row) => Ok(Some(ImageBuild::from_row(&row).map_err(Error::Sql)?)),
        None => Ok(None),
    }
}
