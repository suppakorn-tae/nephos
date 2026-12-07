//! Shape series and shapes (VM-02): presets that fill the size fields.
//!
//! The shipped `n1` series is only a default: admins can add, edit and remove
//! series (e.g. `m1` memory-optimised) and shapes, and choose the default shape.
//! Changing a shape never changes existing VMs — the `shape_id` on a VM is a
//! note of which preset was used at create time.

use sqlx::PgPool;
use uuid::Uuid;

/// A shape series (e.g. `n1` general purpose, gen 1).
#[derive(Clone, Debug, PartialEq, Eq, sqlx::FromRow)]
pub struct ShapeSeries {
    /// The series code, e.g. `n1`.
    pub code: String,
    /// Human-readable description.
    pub description: String,
    /// Sort order for UI lists.
    pub sort_order: i16,
}

/// A shape preset within a series (e.g. `n1.medium`).
#[derive(Clone, Debug, PartialEq, Eq, sqlx::FromRow)]
pub struct Shape {
    /// UUIDv7 identifier (AD-09).
    pub id: Uuid,
    /// The series this shape belongs to.
    pub series_code: String,
    /// The size name within the series, e.g. `medium` or `flex`.
    pub size: String,
    /// vCPUs; `None` for `flex` (custom sizes).
    pub vcpu: Option<i16>,
    /// Memory in MiB; `None` for `flex`.
    pub memory_mib: Option<i32>,
    /// Whether this is the default shape for new VMs.
    pub is_default: bool,
    /// Sort order within the series.
    pub sort_order: i16,
}

/// A shape series with its shapes, for the admin list view.
#[derive(Clone, Debug)]
pub struct ShapeSeriesWithShapes {
    pub series: ShapeSeries,
    pub shapes: Vec<Shape>,
}

/// Input for creating a new shape series.
#[derive(Clone, Debug)]
pub struct NewShapeSeries {
    pub code: String,
    pub description: String,
    pub sort_order: i16,
}

/// Input for creating a new shape.
#[derive(Clone, Debug)]
pub struct NewShape {
    pub series_code: String,
    pub size: String,
    pub vcpu: Option<i16>,
    pub memory_mib: Option<i32>,
    pub is_default: bool,
    pub sort_order: i16,
}

/// Input for updating a shape series.
#[derive(Clone, Debug, Default)]
pub struct UpdateShapeSeries {
    pub description: Option<String>,
    pub sort_order: Option<i16>,
}

/// Input for updating a shape.
#[derive(Clone, Debug, Default)]
pub struct UpdateShape {
    pub size: Option<String>,
    pub vcpu: Option<Option<i16>>,
    pub memory_mib: Option<Option<i32>>,
    pub is_default: Option<bool>,
    pub sort_order: Option<i16>,
}

/// Why a shape operation did not happen.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("database: {0}")]
    Sql(sqlx::Error),
    #[error("series {0} does not exist")]
    SeriesNotFound(String),
    #[error("shape {0} does not exist")]
    ShapeNotFound(Uuid),
    #[error("series code {0} already exists")]
    SeriesCodeTaken(String),
    #[error("shape size {0} already exists in series {1}")]
    ShapeSizeTaken(String, String),
    #[error("series {0} has shapes; delete them first")]
    SeriesHasShapes(String),
    #[error("shape {0} is used by VMs; cannot delete")]
    ShapeInUse(Uuid),
    #[error("series code {0} is invalid")]
    InvalidSeriesCode(String),
    #[error("shape size {0} is invalid")]
    InvalidShapeSize(String),
    #[error("a default shape already exists")]
    DefaultShapeAlreadySet,
    #[error("exactly one default shape is required")]
    DefaultShapeRequired,
    #[error("the flex shape cannot be the default")]
    FlexCannotBeDefault,
    #[error("flex shape must have no vCPU or memory")]
    FlexMustBeEmpty,
    #[error("non-flex shape must have vCPU and memory")]
    NonFlexMustHaveSize,
    #[error("vcpu must be positive")]
    VcpuPositive,
    #[error("memory_mib must be positive")]
    MemoryPositive,
}

impl From<sqlx::Error> for Error {
    fn from(e: sqlx::Error) -> Self {
        // Check for unique constraint violations
        if let sqlx::Error::Database(db_err) = &e
            && let Some(constraint) = db_err.constraint()
        {
            match constraint {
                "shape_series_pkey" => {
                    return Error::SeriesCodeTaken("unknown".to_owned());
                }
                "shapes_series_code_size_key" => {
                    return Error::ShapeSizeTaken("unknown".to_owned(), "unknown".to_owned());
                }
                // The partial unique index `create unique index on shapes ((true)) where is_default`.
                "shapes_expr_idx" => return Error::DefaultShapeAlreadySet,
                _ => {}
            }
        }
        Error::Sql(e)
    }
}

pub type ShapeResult<T> = std::result::Result<T, Error>;

/// Validates a series code: lower-case letter followed by digits.
pub fn valid_series_code(code: &str) -> bool {
    let bytes = code.as_bytes();
    if bytes.len() < 2 {
        return false;
    }
    let Some((first, rest)) = bytes.split_first() else {
        return false;
    };
    first.is_ascii_lowercase() && rest.iter().all(|b| b.is_ascii_digit())
}

/// Validates a shape size: lower-case alphanumeric.
pub fn valid_shape_size(size: &str) -> bool {
    !size.is_empty()
        && size
            .as_bytes()
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

/// Validates a shape's vcpu/memory against its size (flex vs preset).
fn validate_shape(size: &str, vcpu: Option<i16>, memory_mib: Option<i32>) -> ShapeResult<()> {
    if size == "flex" {
        if vcpu.is_some() || memory_mib.is_some() {
            return Err(Error::FlexMustBeEmpty);
        }
        return Ok(());
    }
    let Some(v) = vcpu else {
        return Err(Error::NonFlexMustHaveSize);
    };
    if v <= 0 {
        return Err(Error::VcpuPositive);
    }
    let Some(m) = memory_mib else {
        return Err(Error::NonFlexMustHaveSize);
    };
    if m <= 0 {
        return Err(Error::MemoryPositive);
    }
    Ok(())
}

/// Every series with its shapes, ordered by sort_order.
pub async fn list_all(pool: &PgPool) -> ShapeResult<Vec<ShapeSeriesWithShapes>> {
    let series_rows: Vec<ShapeSeries> = sqlx::query_as(
        "SELECT code, description, sort_order FROM shape_series ORDER BY sort_order, code",
    )
    .fetch_all(pool)
    .await?;

    let shape_rows: Vec<Shape> = sqlx::query_as(
        "SELECT id, series_code, size, vcpu, memory_mib, is_default, sort_order \
         FROM shapes ORDER BY series_code, sort_order, size",
    )
    .fetch_all(pool)
    .await?;

    let mut result = Vec::new();
    for series in series_rows {
        let shapes = shape_rows
            .iter()
            .filter(|s| s.series_code == series.code)
            .cloned()
            .collect();
        result.push(ShapeSeriesWithShapes { series, shapes });
    }
    Ok(result)
}

/// One series by code, or `None`.
pub async fn get_series(pool: &PgPool, code: &str) -> ShapeResult<Option<ShapeSeries>> {
    let series = sqlx::query_as::<_, ShapeSeries>(
        "SELECT code, description, sort_order FROM shape_series WHERE code = $1",
    )
    .bind(code)
    .fetch_optional(pool)
    .await?;
    Ok(series)
}

/// One shape by id, or `None`.
pub async fn get_shape(pool: &PgPool, id: Uuid) -> ShapeResult<Option<Shape>> {
    let shape = sqlx::query_as::<_, Shape>(
        "SELECT id, series_code, size, vcpu, memory_mib, is_default, sort_order \
         FROM shapes WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    Ok(shape)
}

/// The default shape (the one with `is_default = true`), or `None`.
pub async fn get_default_shape(pool: &PgPool) -> ShapeResult<Option<Shape>> {
    let shape = sqlx::query_as::<_, Shape>(
        "SELECT id, series_code, size, vcpu, memory_mib, is_default, sort_order \
         FROM shapes WHERE is_default",
    )
    .fetch_optional(pool)
    .await?;
    Ok(shape)
}

/// Creates a new shape series.
pub async fn create_series(pool: &PgPool, new: &NewShapeSeries) -> ShapeResult<ShapeSeries> {
    if !valid_series_code(&new.code) {
        return Err(Error::InvalidSeriesCode(new.code.clone()));
    }
    let series = sqlx::query_as::<_, ShapeSeries>(
        "INSERT INTO shape_series (code, description, sort_order) VALUES ($1, $2, $3) \
         RETURNING code, description, sort_order",
    )
    .bind(&new.code)
    .bind(&new.description)
    .bind(new.sort_order)
    .fetch_one(pool)
    .await?;
    Ok(series)
}

/// Creates a new shape in a series.
pub async fn create_shape(pool: &PgPool, new: &NewShape) -> ShapeResult<Shape> {
    // Validate series exists
    let _series = get_series(pool, &new.series_code)
        .await?
        .ok_or(Error::SeriesNotFound(new.series_code.clone()))?;

    if !valid_shape_size(&new.size) {
        return Err(Error::InvalidShapeSize(new.size.clone()));
    }

    // Validate shape data
    validate_shape(&new.size, new.vcpu, new.memory_mib)?;

    if new.is_default && new.size == "flex" {
        return Err(Error::FlexCannotBeDefault);
    }

    let shape = sqlx::query_as::<_, Shape>(
        "INSERT INTO shapes (series_code, size, vcpu, memory_mib, is_default, sort_order) \
         VALUES ($1, $2, $3, $4, $5, $6) \
         RETURNING id, series_code, size, vcpu, memory_mib, is_default, sort_order",
    )
    .bind(&new.series_code)
    .bind(&new.size)
    .bind(new.vcpu)
    .bind(new.memory_mib)
    .bind(new.is_default)
    .bind(new.sort_order)
    .fetch_one(pool)
    .await?;
    Ok(shape)
}

/// Updates a shape series.
pub async fn update_series(
    pool: &PgPool,
    code: &str,
    change: &UpdateShapeSeries,
) -> ShapeResult<ShapeSeries> {
    let current = get_series(pool, code)
        .await?
        .ok_or(Error::SeriesNotFound(code.to_owned()))?;

    let description = change
        .description
        .as_deref()
        .unwrap_or(&current.description);
    let sort_order = change.sort_order.unwrap_or(current.sort_order);

    let series = sqlx::query_as::<_, ShapeSeries>(
        "UPDATE shape_series SET description = $2, sort_order = $3 WHERE code = $1 \
         RETURNING code, description, sort_order",
    )
    .bind(code)
    .bind(description)
    .bind(sort_order)
    .fetch_one(pool)
    .await?;
    Ok(series)
}

/// Updates a shape.
pub async fn update_shape(pool: &PgPool, id: Uuid, change: &UpdateShape) -> ShapeResult<Shape> {
    let current = get_shape(pool, id).await?.ok_or(Error::ShapeNotFound(id))?;

    let size = change.size.as_deref().unwrap_or(&current.size);
    let vcpu = change.vcpu.unwrap_or(current.vcpu);
    let memory_mib = change.memory_mib.unwrap_or(current.memory_mib);
    let is_default = change.is_default.unwrap_or(current.is_default);
    let sort_order = change.sort_order.unwrap_or(current.sort_order);

    if !valid_shape_size(size) {
        return Err(Error::InvalidShapeSize(size.to_owned()));
    }

    // Validate shape data
    validate_shape(size, vcpu, memory_mib)?;

    if is_default && size == "flex" {
        return Err(Error::FlexCannotBeDefault);
    }

    // Refuse to clear the last default in the same statement that applies
    // the change, so the check and the write cannot race.
    let removing_last_default = !is_default && current.is_default;
    let shape = sqlx::query_as::<_, Shape>(
        "UPDATE shapes SET size = $2, vcpu = $3, memory_mib = $4, is_default = $5, sort_order = $6 \
         WHERE id = $1 \
           AND NOT ($7 AND is_default AND (SELECT count(*) FROM shapes WHERE is_default) = 1) \
         RETURNING id, series_code, size, vcpu, memory_mib, is_default, sort_order",
    )
    .bind(id)
    .bind(size)
    .bind(vcpu)
    .bind(memory_mib)
    .bind(is_default)
    .bind(sort_order)
    .bind(removing_last_default)
    .fetch_optional(pool)
    .await?;
    match shape {
        Some(shape) => Ok(shape),
        None if removing_last_default => {
            // Re-check so a racing change reads as the right error; the
            // write itself was atomic, so no bad state is possible.
            let count: i64 = sqlx::query_scalar("SELECT count(*) FROM shapes WHERE is_default")
                .fetch_one(pool)
                .await?;
            match get_shape(pool, id).await? {
                Some(s) if s.is_default && count == 1 => Err(Error::DefaultShapeRequired),
                _ => Err(Error::ShapeNotFound(id)),
            }
        }
        None => Err(Error::ShapeNotFound(id)),
    }
}

/// Deletes a shape series (only if it has no shapes).
pub async fn delete_series(pool: &PgPool, code: &str) -> ShapeResult<()> {
    // One statement: the delete cannot race a concurrent shape insert.
    let done = sqlx::query(
        "DELETE FROM shape_series WHERE code = $1 \
         AND NOT EXISTS (SELECT 1 FROM shapes WHERE series_code = $1)",
    )
    .bind(code)
    .execute(pool)
    .await?;
    if done.rows_affected() == 0 {
        // Best-effort classification; the write itself was safe either way.
        let exists = get_series(pool, code).await?.is_some();
        return if exists {
            Err(Error::SeriesHasShapes(code.to_owned()))
        } else {
            Err(Error::SeriesNotFound(code.to_owned()))
        };
    }
    Ok(())
}

/// Deletes a shape (only if no VM uses it and it is not the last default).
pub async fn delete_shape(pool: &PgPool, id: Uuid) -> ShapeResult<()> {
    // One statement: the delete cannot race a concurrent VM insert or a
    // concurrent "set this other shape default" change.
    let done = sqlx::query(
        "DELETE FROM shapes WHERE id = $1 \
         AND NOT EXISTS (SELECT 1 FROM virtual_machines WHERE shape_id = $1) \
         AND NOT (is_default AND (SELECT count(*) FROM shapes WHERE is_default) = 1)",
    )
    .bind(id)
    .execute(pool)
    .await?;
    if done.rows_affected() == 0 {
        // Best-effort classification; the write itself was safe either way.
        match get_shape(pool, id).await? {
            None => return Err(Error::ShapeNotFound(id)),
            Some(shape) => {
                let used: i64 =
                    sqlx::query_scalar("SELECT count(*) FROM virtual_machines WHERE shape_id = $1")
                        .bind(id)
                        .fetch_one(pool)
                        .await?;
                if used > 0 {
                    return Err(Error::ShapeInUse(id));
                }
                let defaults: i64 =
                    sqlx::query_scalar("SELECT count(*) FROM shapes WHERE is_default")
                        .fetch_one(pool)
                        .await?;
                if shape.is_default && defaults == 1 {
                    return Err(Error::DefaultShapeRequired);
                }
                return Err(Error::ShapeNotFound(id));
            }
        }
    }
    Ok(())
}

/// Sets the default shape (clears the previous default).
pub async fn set_default_shape(pool: &PgPool, id: Uuid) -> ShapeResult<Shape> {
    let mut tx = pool.begin().await?;

    // Verify shape exists (read from pool, not transaction - just a read)
    let shape = get_shape(pool, id).await?.ok_or(Error::ShapeNotFound(id))?;
    if shape.size == "flex" {
        return Err(Error::FlexCannotBeDefault);
    }

    // Clear current default
    sqlx::query("UPDATE shapes SET is_default = false WHERE is_default")
        .execute(&mut *tx)
        .await?;

    // Set new default
    let shape = sqlx::query_as::<_, Shape>(
        "UPDATE shapes SET is_default = true WHERE id = $1 \
         RETURNING id, series_code, size, vcpu, memory_mib, is_default, sort_order",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;

    tx.commit().await?;
    Ok(shape)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Database, TestDatabase};

    async fn fresh() -> Option<(TestDatabase, Database)> {
        let test = match TestDatabase::new().await {
            Ok(t) => t,
            Err(e) => {
                eprintln!("nephos-store: no test Postgres (set NEPHOS_TEST_ADMIN_URL): {e}");
                return None;
            }
        };
        let db = Database::connect(test.url()).await.expect("connect");
        Some((test, db))
    }

    #[tokio::test]
    async fn list_all_includes_seeded_n1() {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        let pool = db.pool();
        let all = list_all(pool).await.expect("list");
        let n1 = all
            .iter()
            .find(|s| s.series.code == "n1")
            .expect("n1 series");
        assert_eq!(n1.shapes.len(), 6);
        let sizes: Vec<_> = n1.shapes.iter().map(|s| s.size.as_str()).collect();
        assert_eq!(
            sizes,
            ["micro", "xsmall", "small", "medium", "large", "flex"]
        );
        let medium = n1
            .shapes
            .iter()
            .find(|s| s.size == "medium")
            .expect("medium");
        assert!(medium.is_default);
        assert_eq!(medium.vcpu, Some(4));
        assert_eq!(medium.memory_mib, Some(8192));
        let flex = n1.shapes.iter().find(|s| s.size == "flex").expect("flex");
        assert!(!flex.is_default);
        assert_eq!(flex.vcpu, None);
        assert_eq!(flex.memory_mib, None);
    }

    #[tokio::test]
    async fn get_default_shape_returns_medium() {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        let pool = db.pool();
        let shape = get_default_shape(pool)
            .await
            .expect("default")
            .expect("exists");
        assert_eq!(shape.size, "medium");
        assert!(shape.is_default);
    }

    #[tokio::test]
    async fn create_series_rejects_invalid_code() {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        let pool = db.pool();
        let err = create_series(
            pool,
            &NewShapeSeries {
                code: "N1".to_owned(),
                description: "test".to_owned(),
                sort_order: 0,
            },
        )
        .await
        .expect_err("invalid code");
        assert!(matches!(err, Error::InvalidSeriesCode(_)));
    }

    #[tokio::test]
    async fn create_shape_refuses_a_second_default() {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        let pool = db.pool();
        // n1.medium is seeded as the only default.
        let err = create_shape(
            pool,
            &NewShape {
                series_code: "n1".to_owned(),
                size: "big".to_owned(),
                vcpu: Some(16),
                memory_mib: Some(32768),
                is_default: true,
                sort_order: 10,
            },
        )
        .await
        .expect_err("second default");
        assert!(matches!(err, Error::DefaultShapeAlreadySet));
    }

    #[tokio::test]
    async fn update_shape_refuses_to_clear_the_last_default() {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        let pool = db.pool();
        let current = get_default_shape(pool)
            .await
            .expect("default")
            .expect("exists");
        let err = update_shape(
            pool,
            current.id,
            &UpdateShape {
                is_default: Some(false),
                ..UpdateShape::default()
            },
        )
        .await
        .expect_err("last default");
        assert!(matches!(err, Error::DefaultShapeRequired));
        // The default is still there.
        let still = get_default_shape(pool)
            .await
            .expect("default")
            .expect("exists");
        assert_eq!(still.id, current.id);
    }

    #[tokio::test]
    async fn flex_cannot_be_the_default_shape() {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        let pool = db.pool();
        let flex = list_all(pool)
            .await
            .expect("list")
            .into_iter()
            .find(|s| s.series.code == "n1")
            .and_then(|s| s.shapes.into_iter().find(|s| s.size == "flex"))
            .expect("flex");
        let err = set_default_shape(pool, flex.id)
            .await
            .expect_err("flex default");
        assert!(matches!(err, Error::FlexCannotBeDefault));
        // And via create, in a series that exists:
        create_series(
            pool,
            &NewShapeSeries {
                code: "m1".to_owned(),
                description: "test".to_owned(),
                sort_order: 1,
            },
        )
        .await
        .expect("m1");
        let err = create_shape(
            pool,
            &NewShape {
                series_code: "m1".to_owned(),
                size: "flex".to_owned(),
                vcpu: None,
                memory_mib: None,
                is_default: true,
                sort_order: 0,
            },
        )
        .await
        .expect_err("flex default");
        assert!(matches!(err, Error::FlexCannotBeDefault));
    }

    #[tokio::test]
    async fn create_shape_validates_flex() {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        let pool = db.pool();
        let err = create_shape(
            pool,
            &NewShape {
                series_code: "n1".to_owned(),
                size: "flex".to_owned(),
                vcpu: Some(2),
                memory_mib: Some(4096),
                is_default: false,
                sort_order: 10,
            },
        )
        .await
        .expect_err("flex must be empty");
        assert!(matches!(err, Error::FlexMustBeEmpty));
    }

    #[tokio::test]
    async fn create_shape_validates_preset() {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        let pool = db.pool();
        let err = create_shape(
            pool,
            &NewShape {
                series_code: "n1".to_owned(),
                size: "custom".to_owned(),
                vcpu: None,
                memory_mib: None,
                is_default: false,
                sort_order: 10,
            },
        )
        .await
        .expect_err("preset must have size");
        assert!(matches!(err, Error::NonFlexMustHaveSize));
    }

    #[tokio::test]
    async fn delete_shape_refused_when_in_use() {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        let pool = db.pool();

        // Need a project, subnet, image_build, storage_class, host to create a VM
        let _project_id: Uuid =
            sqlx::query_scalar("INSERT INTO projects (name) VALUES ('test') RETURNING id")
                .fetch_one(pool)
                .await
                .expect("project");
        let class_id: Uuid =
            sqlx::query_scalar("INSERT INTO storage_classes (name) VALUES ('test') RETURNING id")
                .fetch_one(pool)
                .await
                .expect("class");
        let host_id: Uuid = sqlx::query_scalar("INSERT INTO hosts (name, pve_node, cpu_threads, memory_mib) VALUES ('h', 'h', 16, 32768) RETURNING id")
            .fetch_one(pool).await.expect("host");
        let storage_id: Uuid = sqlx::query_scalar("INSERT INTO host_storages (host_id, pve_storage, total_bytes, used_bytes) VALUES ($1, 'local-lvm', 1000000000000, 100000000000) RETURNING id")
            .bind(host_id).fetch_one(pool).await.expect("storage");
        sqlx::query("UPDATE host_storages SET storage_class_id = $1 WHERE id = $2")
            .bind(class_id)
            .bind(storage_id)
            .execute(pool)
            .await
            .expect("set class");
        let vpc_id: Uuid = {
            let resource_id: Uuid = sqlx::query_scalar("INSERT INTO resources (project_id, kind, name) VALUES ($1, 'vpc', 'test-vpc') RETURNING id")
                .bind(_project_id)
                .fetch_one(pool)
                .await
                .expect("vpc resource");
            sqlx::query_scalar(
                "INSERT INTO vpcs (id, vrf_vni, sdn_zone) VALUES ($1, 6000, 'testvpc') RETURNING id",
            )
            .bind(resource_id)
            .fetch_one(pool)
            .await
            .expect("vpc")
        };
        let subnet_id: Uuid = {
            let resource_id: Uuid = sqlx::query_scalar("INSERT INTO resources (project_id, kind, name) VALUES ($1, 'subnet', 'test-subnet') RETURNING id")
                .bind(_project_id)
                .fetch_one(pool)
                .await
                .expect("resource");
            sqlx::query_scalar(
                "INSERT INTO subnets (id, kind, vpc_id, cidr, vni, vnet_id) VALUES ($1, 'subnet', $2, '10.10.10.0/24', 1, 'vnet1') RETURNING id",
            )
            .bind(resource_id)
            .bind(vpc_id)
            .fetch_one(pool)
            .await
            .expect("subnet")
        };
        let release_id: Uuid = sqlx::query_scalar("INSERT INTO image_releases (distro, release, display_name) VALUES ('ubuntu', '24.04', 'Ubuntu 24.04') RETURNING id")
            .fetch_one(pool).await.expect("release");
        let build_id: Uuid = sqlx::query_scalar("INSERT INTO image_builds (release_id, serial, reason) VALUES ($1, '1', 'new_release') RETURNING id")
            .bind(release_id).fetch_one(pool).await.expect("build");
        let shape = get_shape(pool, uuid::uuid!("0195f3c0-0a8e-7b3e-8c5f-0a8e7b3e8c5f"))
            .await
            .expect("get shape")
            .expect("micro");
        let vmid: i32 = sqlx::query_scalar(
            "INSERT INTO vmids (vmid, purpose) VALUES (10000, 'vm') RETURNING vmid",
        )
        .fetch_one(pool)
        .await
        .expect("vmid");

        let vm_id: Uuid = sqlx::query_scalar("INSERT INTO resources (project_id, kind, name) VALUES ($1, 'vm', 'test-vm') RETURNING id")
            .bind(_project_id)
            .fetch_one(pool)
            .await
            .expect("vm resource");
        sqlx::query(
            "INSERT INTO virtual_machines (id, kind, vmid, subnet_id, host_id, image_build_id, shape_id, \
             vcpu, memory_mib, boot_disk_gib, boot_storage_class_id, boot_storage_id, cpu_type, \
             mac_address, login_user) \
             VALUES ($1, 'vm', $2, $3, $4, $5, $6, 1, 1024, 10, $7, $8, 'x86-64-v3', \
             'aa:bb:cc:dd:ee:ff', 'ubuntu')"
        )
        .bind(vm_id)
        .bind(vmid)
        .bind(subnet_id)
        .bind(host_id)
        .bind(build_id)
        .bind(shape.id)
        .bind(class_id)
        .bind(storage_id)
        .execute(pool).await.expect("create vm");

        let err = delete_shape(pool, shape.id)
            .await
            .expect_err("shape in use");
        assert!(matches!(err, Error::ShapeInUse(_)));
    }

    #[tokio::test]
    async fn set_default_shape_clears_previous() {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        let pool = db.pool();

        let old_default = get_default_shape(pool).await.expect("old").expect("exists");
        let new_default = get_shape(pool, uuid::uuid!("0195f3c0-0a8e-7b3e-8c5f-0a8e7b3e8c63"))
            .await
            .expect("get large")
            .expect("large");

        let updated = set_default_shape(pool, new_default.id)
            .await
            .expect("set default");
        assert!(updated.is_default);
        assert_eq!(updated.size, "large");

        let old = get_shape(pool, old_default.id)
            .await
            .expect("get old")
            .expect("exists");
        assert!(!old.is_default);
    }
}
