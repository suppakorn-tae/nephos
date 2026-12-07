//! Image source store: create, list, get, update and delete sources against
//! the `image_sources` table, plus release (family) helpers for the tracker
//! (IMG-02, IMG-03).

use sqlx::FromRow;
use sqlx::PgPool;
use time::Date;
use uuid::Uuid;

use super::model::{CreateSource, ImageRelease, Source, UpdateSource};

/// Why an image source operation did not happen.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The database refused the query.
    #[error("database: {0}")]
    Sql(#[from] sqlx::Error),
    /// Fetching a release index over HTTP failed.
    #[error("http: {0}")]
    Http(#[from] reqwest::Error),
    /// No source has this id.
    #[error("no image source has this id")]
    NotFound,
    /// The source name is already taken.
    #[error("the image source name {0:?} is already taken")]
    NameTaken(String),
    /// The source did not pass validation.
    #[error("invalid image source: {0}")]
    Invalid(#[from] super::model::ValidationError),
    /// The release index could not be parsed.
    #[error("release index: {0}")]
    IndexParse(String),
}

const INSERT_SOURCE: &str = "insert into image_sources (name, source_kind, distro, index_url, track, offered, \
    update_rule, default_login_user, keep_builds, enabled) \
    values ($1, $2::image_source_kind, $3, $4, $5::image_track, $6, $7::update_rule, $8, \
    $9, $10) \
    returning id, name, source_kind, distro, index_url, track, offered, update_rule, \
    default_release_id, keep_builds, default_login_user, enabled";

const LIST_SOURCES_ALL: &str = "select id, name, source_kind, distro, index_url, track, offered, \
    update_rule, default_release_id, keep_builds, default_login_user, enabled \
    from image_sources order by name";
const LIST_SOURCES_ENABLED: &str = "select id, name, source_kind, distro, index_url, track, offered, \
    update_rule, default_release_id, keep_builds, default_login_user, enabled \
    from image_sources where enabled order by name";

const GET_SOURCE: &str = "select id, name, source_kind, distro, index_url, track, offered, \
    update_rule, default_release_id, keep_builds, default_login_user, enabled \
    from image_sources where id = $1";

const UPDATE_SOURCE: &str = "update image_sources \
    set name = coalesce($1::text, name), \
        source_kind = coalesce($2::image_source_kind, source_kind), \
        distro = coalesce($3::text, distro), \
        index_url = coalesce($4::text, index_url), \
        track = coalesce($5::image_track, track), \
        offered = coalesce($6::smallint, offered), \
        update_rule = coalesce($7::update_rule, update_rule), \
        default_release_id = coalesce($8::uuid, default_release_id), \
        keep_builds = coalesce($9::smallint, keep_builds), \
        default_login_user = coalesce($10::text, default_login_user), \
        enabled = coalesce($11::boolean, enabled) \
    where id = $12::uuid \
    returning id, name, source_kind, distro, index_url, track, offered, update_rule, \
    default_release_id, keep_builds, default_login_user, enabled";

const DELETE_SOURCE: &str = "delete from image_sources where id = $1";

const GET_RELEASE_BY_VERSION: &str = "select id, source_id, project_id, distro, release, codename, \
    display_name, eol_standard, offered, login_user, keep_builds \
    from image_releases where source_id = $1 and release = $2";

const LIST_RELEASES_FOR_SOURCE: &str = "select id, source_id, project_id, distro, release, codename, \
    display_name, eol_standard, offered, login_user, keep_builds \
    from image_releases where source_id = $1 order by release";

const CREATE_RELEASE: &str = "insert into image_releases (source_id, distro, release, codename, display_name, \
    eol_standard, offered, login_user, keep_builds) \
    values ($1, $2, $3, $4, $5, $6, $7, $8, $9) \
    returning id, source_id, project_id, distro, release, codename, \
    display_name, eol_standard, offered, login_user, keep_builds";

const SET_RELEASE_OFFERED: &str = "update image_releases set offered = $1 where id = $2";

const SET_SOURCE_DEFAULT_RELEASE: &str =
    "update image_sources set default_release_id = $1 where id = $2";

/// Creates a source after validating it. Returns `NameTaken` when the name is
/// already in use.
pub async fn create_source(pool: &PgPool, input: CreateSource) -> Result<Source> {
    let source = input.validate()?;
    let row = sqlx::query(INSERT_SOURCE)
        .bind(&source.name)
        .bind(&source.source_kind)
        .bind(&source.distro)
        .bind(&source.index_url)
        .bind(&source.track)
        .bind(source.offered)
        .bind(&source.update_rule)
        .bind(&source.default_login_user)
        .bind(source.keep_builds)
        .bind(source.enabled)
        .fetch_one(pool)
        .await
        .map_err(|e| match e {
            sqlx::Error::Database(d) if d.constraint() == Some("image_sources_name_key") => {
                Error::NameTaken(source.name)
            }
            e => Error::Sql(e),
        })?;
    Source::from_row(&row).map_err(Error::Sql)
}

/// Every source, ordered by name. When `enabled_only` is true, only enabled
/// sources are returned (the tracker and Create VM look here).
pub async fn list_sources(pool: &PgPool, enabled_only: bool) -> Result<Vec<Source>> {
    let sql = if enabled_only {
        LIST_SOURCES_ENABLED
    } else {
        LIST_SOURCES_ALL
    };
    let rows = sqlx::query(sql).fetch_all(pool).await?;
    rows.into_iter()
        .map(|row| Source::from_row(&row).map_err(Error::Sql))
        .collect()
}

/// One source by id, or `NotFound`.
pub async fn get_source(pool: &PgPool, id: Uuid) -> Result<Source> {
    get_source_opt(pool, id).await?.ok_or(Error::NotFound)
}

/// One source by id, working on any executor (pool or transaction).
async fn get_source_opt<'e>(
    executor: impl sqlx::PgExecutor<'e>,
    id: Uuid,
) -> Result<Option<Source>> {
    let row = sqlx::query(GET_SOURCE)
        .bind(id)
        .fetch_optional(executor)
        .await?;
    match row {
        Some(row) => Ok(Some(Source::from_row(&row).map_err(Error::Sql)?)),
        None => Ok(None),
    }
}

/// Updates the fields given in `input`. Unset fields keep their current value.
pub async fn update_source(pool: &PgPool, id: Uuid, input: UpdateSource) -> Result<Source> {
    let mut tx = pool.begin().await?;
    // The source must exist.
    get_source_opt(&mut *tx, id).await?;
    let row = sqlx::query(UPDATE_SOURCE)
        .bind(input.name)
        .bind(input.source_kind)
        .bind(input.distro)
        .bind(input.index_url.flatten())
        .bind(input.track)
        .bind(input.offered)
        .bind(input.update_rule)
        .bind(input.default_release_id.flatten())
        .bind(input.keep_builds)
        .bind(input.default_login_user)
        .bind(input.enabled)
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;
    Source::from_row(&row).map_err(Error::Sql)
}

/// Removes the source row. Fails with `NotFound` when there is no such
/// source.
pub async fn delete_source(pool: &PgPool, id: Uuid) -> Result<()> {
    let mut tx = pool.begin().await?;
    get_source_opt(&mut *tx, id).await?; // nothing to delete is a clear error
    let deleted = sqlx::query(DELETE_SOURCE)
        .bind(id)
        .execute(&mut *tx)
        .await?
        .rows_affected()
        == 1;
    tx.commit().await?;
    if deleted {
        Ok(())
    } else {
        Err(Error::NotFound)
    }
}

/// One release by source and version, or `None`.
pub async fn get_release_by_version(
    pool: &PgPool,
    source_id: Uuid,
    release: &str,
) -> Result<Option<ImageRelease>> {
    get_release_by_version_opt(pool, source_id, release).await
}

/// One release by source and version, working on any executor.
async fn get_release_by_version_opt<'e>(
    executor: impl sqlx::PgExecutor<'e>,
    source_id: Uuid,
    release: &str,
) -> Result<Option<ImageRelease>> {
    let row = sqlx::query(GET_RELEASE_BY_VERSION)
        .bind(source_id)
        .bind(release)
        .fetch_optional(executor)
        .await?;
    match row {
        Some(row) => Ok(Some(ImageRelease::from_row(&row).map_err(Error::Sql)?)),
        None => Ok(None),
    }
}

/// Every release of a source, ordered by release version.
pub async fn list_releases_for_source(pool: &PgPool, source_id: Uuid) -> Result<Vec<ImageRelease>> {
    let rows = sqlx::query(LIST_RELEASES_FOR_SOURCE)
        .bind(source_id)
        .fetch_all(pool)
        .await?;
    rows.into_iter()
        .map(|row| ImageRelease::from_row(&row).map_err(Error::Sql))
        .collect()
}

/// Creates a release (a family) for a source.
/// Parameters for creating a release (a family) for a source.
#[derive(Clone, Debug)]
pub struct NewRelease {
    /// The distro (`ubuntu`, `debian`, `rocky`, ...).
    pub distro: String,
    /// The release version (`26.04`, `24.04`, ...).
    pub release: String,
    /// The distro codename, if any.
    pub codename: Option<String>,
    /// Human-readable name.
    pub display_name: String,
    /// Standard support end date, if known.
    pub eol_standard: Option<Date>,
    /// Whether the release is offered for Create VM.
    pub offered: bool,
    /// The default login user for images built from this release.
    pub login_user: Option<String>,
    /// How many builds per release are kept.
    pub keep_builds: i16,
}

/// Creates a release (a family) for a source.
pub async fn create_release(
    pool: &PgPool,
    source_id: Uuid,
    params: &NewRelease,
) -> Result<ImageRelease> {
    let row = sqlx::query(CREATE_RELEASE)
        .bind(source_id)
        .bind(&params.distro)
        .bind(&params.release)
        .bind(&params.codename)
        .bind(&params.display_name)
        .bind(params.eol_standard)
        .bind(params.offered)
        .bind(&params.login_user)
        .bind(params.keep_builds)
        .fetch_one(pool)
        .await?;
    ImageRelease::from_row(&row).map_err(Error::Sql)
}

/// Marks a release as offered or not offered for Create VM.
pub async fn set_release_offered(pool: &PgPool, release_id: Uuid, offered: bool) -> Result<()> {
    sqlx::query(SET_RELEASE_OFFERED)
        .bind(offered)
        .bind(release_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Sets the source's default release. Passing `None` clears it.
pub async fn set_source_default_release(
    pool: &PgPool,
    source_id: Uuid,
    release_id: Option<Uuid>,
) -> Result<()> {
    sqlx::query(SET_SOURCE_DEFAULT_RELEASE)
        .bind(release_id)
        .bind(source_id)
        .execute(pool)
        .await?;
    Ok(())
}

pub type Result<T> = std::result::Result<T, Error>;
