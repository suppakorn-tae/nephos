//! Admin shapes and series management (VM-02).
//!
//! Admins can list, create, edit and delete shape series (e.g. `n1`, `m1`)
//! and shapes (e.g. `n1.medium`, `n1.flex`), and choose the default shape.
//! Changing a shape never changes existing VMs — the `shape_id` on a VM is a
//! note of which preset was used at create time.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use nephos_store::shapes as store_shapes;
use serde::{Deserialize, Serialize};
use serde_json;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Caller, Error, ErrorView};

/// Path of `GET|POST /api/admin/shapes`.
pub const SHAPES_PATH: &str = "/api/admin/shapes";
/// Path of `PATCH|DELETE /api/admin/shapes/{id}`.
pub const SHAPE_PATH: &str = "/api/admin/shapes/{id}";
/// Path of `POST /api/admin/shapes/default`.
pub const SHAPES_DEFAULT_PATH: &str = "/api/admin/shapes/default";

/// Body of `POST /api/admin/shapes` for a series.
#[derive(Debug, Deserialize, ToSchema)]
pub struct CreateSeriesRequest {
    /// Series code: lower-case letter followed by digits (e.g. `n1`, `m1`).
    pub code: String,
    /// Human-readable description.
    pub description: String,
    /// Sort order for UI lists.
    #[serde(default)]
    pub sort_order: i16,
}

/// Body of `POST /api/admin/shapes` for a shape.
#[derive(Debug, Deserialize, ToSchema)]
pub struct CreateShapeRequest {
    /// The series this shape belongs to (must exist).
    pub series_code: String,
    /// The size name within the series (e.g. `medium`, `flex`).
    pub size: String,
    /// vCPUs; omit or `null` for `flex` (custom sizes).
    pub vcpu: Option<i16>,
    /// Memory in MiB; omit or `null` for `flex`.
    pub memory_mib: Option<i32>,
    /// Whether this is the default shape for new VMs.
    #[serde(default)]
    pub is_default: bool,
    /// Sort order within the series.
    #[serde(default)]
    pub sort_order: i16,
}

/// Body of `PATCH /api/admin/shapes/{id}` for a series.
#[derive(Debug, Deserialize, ToSchema, Default)]
pub struct UpdateSeriesRequest {
    /// New description.
    #[serde(default)]
    pub description: Option<String>,
    /// New sort order.
    #[serde(default)]
    pub sort_order: Option<i16>,
}

/// Body of `PATCH /api/admin/shapes/{id}` for a shape.
#[derive(Debug, Deserialize, ToSchema, Default)]
pub struct UpdateShapeRequest {
    /// New size name.
    #[serde(default)]
    pub size: Option<String>,
    /// New vCPUs; `null` to clear (only for `flex`).
    #[serde(default)]
    pub vcpu: Option<Option<i16>>,
    /// New memory in MiB; `null` to clear (only for `flex`).
    #[serde(default)]
    pub memory_mib: Option<Option<i32>>,
    /// New default flag.
    #[serde(default)]
    pub is_default: Option<bool>,
    /// New sort order.
    #[serde(default)]
    pub sort_order: Option<i16>,
}

/// Body of `POST /api/admin/shapes/default`.
#[derive(Debug, Deserialize, ToSchema)]
pub struct SetDefaultShapeRequest {
    /// The shape ID to make default.
    pub shape_id: Uuid,
}

/// A shape series with its shapes, as the API returns it.
#[derive(Debug, Serialize, ToSchema)]
pub struct ShapeSeriesView {
    /// Series code (e.g. `n1`).
    pub code: String,
    /// Human-readable description.
    pub description: String,
    /// Sort order.
    pub sort_order: i16,
    /// Shapes in this series.
    pub shapes: Vec<ShapeView>,
}

/// A shape preset, as the API returns it.
#[derive(Debug, Serialize, ToSchema)]
pub struct ShapeView {
    /// Shape UUID.
    pub id: Uuid,
    /// Series code.
    pub series_code: String,
    /// Size name (e.g. `medium`, `flex`).
    pub size: String,
    /// Full name (e.g. `n1.medium`).
    pub name: String,
    /// vCPUs; `null` for `flex`.
    pub vcpu: Option<i16>,
    /// Memory in MiB; `null` for `flex`.
    pub memory_mib: Option<i32>,
    /// Whether this is the default shape.
    pub is_default: bool,
    /// Sort order.
    pub sort_order: i16,
}

impl From<store_shapes::ShapeSeriesWithShapes> for ShapeSeriesView {
    fn from(s: store_shapes::ShapeSeriesWithShapes) -> Self {
        Self {
            code: s.series.code,
            description: s.series.description,
            sort_order: s.series.sort_order,
            shapes: s.shapes.into_iter().map(ShapeView::from).collect(),
        }
    }
}

impl From<store_shapes::Shape> for ShapeView {
    fn from(s: store_shapes::Shape) -> Self {
        let name = format!("{}.{}", s.series_code, s.size);
        Self {
            id: s.id,
            series_code: s.series_code,
            size: s.size,
            name,
            vcpu: s.vcpu,
            memory_mib: s.memory_mib,
            is_default: s.is_default,
            sort_order: s.sort_order,
        }
    }
}

/// `GET /api/admin/shapes` — every series and its shapes, ordered.
#[utoipa::path(
    get,
    path = "/api/admin/shapes",
    tag = "admin",
    responses(
        (status = 200, description = "All series and shapes", body = Vec<ShapeSeriesView>),
        (status = 401, description = "Not signed in", body = ErrorView),
        (status = 403, description = "Not an administrator", body = ErrorView)
    )
)]
pub async fn list_shapes(
    State(state): State<AppState>,
    caller: Caller,
) -> Result<Json<Vec<ShapeSeriesView>>, Error> {
    caller.require_admin()?;
    let all = store_shapes::list_all(state.db().pool()).await?;
    Ok(Json(all.into_iter().map(ShapeSeriesView::from).collect()))
}

/// `POST /api/admin/shapes` — create a series or a shape.
///
/// The request body must contain either `code` (series) or `series_code` (shape).
#[utoipa::path(
    post,
    path = "/api/admin/shapes",
    tag = "admin",
    request_body(content = CreateSeriesRequest, description = "Create a series"),
    request_body(content = CreateShapeRequest, description = "Create a shape"),
    responses(
        (status = 201, description = "The created series or shape"),
        (status = 400, description = "The request cannot be used", body = ErrorView),
        (status = 401, description = "Not signed in", body = ErrorView),
        (status = 403, description = "Not an administrator", body = ErrorView),
        (status = 404, description = "The series does not exist", body = ErrorView),
        (status = 409, description = "The series code or shape size is taken, or a default shape already exists", body = ErrorView),
        (status = 422, description = "Validation failed", body = ErrorView)
    )
)]
pub async fn create_shape_or_series(
    State(state): State<AppState>,
    caller: Caller,
    Json(body): Json<serde_json::Value>,
) -> Result<(StatusCode, Json<serde_json::Value>), Error> {
    caller.require_admin()?;
    let pool = state.db().pool();

    // Determine if this is a series or shape request by checking for `code` vs `series_code`
    if body.get("code").is_some() {
        // Series creation
        let req: CreateSeriesRequest = serde_json::from_value(body)
            .map_err(|_| Error::BadRequest("invalid series request body"))?;
        if !store_shapes::valid_series_code(&req.code) {
            return Err(Error::BadRequest(
                "series code must be a lower-case letter followed by digits",
            ));
        }
        let series = store_shapes::create_series(
            pool,
            &store_shapes::NewShapeSeries {
                code: req.code,
                description: req.description,
                sort_order: req.sort_order,
            },
        )
        .await
        .map_err(map_shape_error)?;
        let view = ShapeSeriesView::from(store_shapes::ShapeSeriesWithShapes {
            series,
            shapes: vec![],
        });
        let body = serde_json::to_value(view)
            .map_err(|e| Error::Internal(format!("failed to encode series view: {e}")))?;
        Ok((StatusCode::CREATED, Json(body)))
    } else if body.get("series_code").is_some() {
        // Shape creation
        let req: CreateShapeRequest = serde_json::from_value(body)
            .map_err(|_| Error::BadRequest("invalid shape request body"))?;
        if !store_shapes::valid_shape_size(&req.size) {
            return Err(Error::BadRequest(
                "shape size must be lower-case alphanumeric",
            ));
        }
        let shape = store_shapes::create_shape(
            pool,
            &store_shapes::NewShape {
                series_code: req.series_code,
                size: req.size,
                vcpu: req.vcpu,
                memory_mib: req.memory_mib,
                is_default: req.is_default,
                sort_order: req.sort_order,
            },
        )
        .await
        .map_err(map_shape_error)?;
        let body = serde_json::to_value(ShapeView::from(shape))
            .map_err(|e| Error::Internal(format!("failed to encode shape view: {e}")))?;
        Ok((StatusCode::CREATED, Json(body)))
    } else {
        Err(Error::BadRequest(
            "request must contain either 'code' (series) or 'series_code' (shape)",
        ))
    }
}

/// `PATCH /api/admin/shapes/{id}` — update a series or a shape.
///
/// The ID is a UUID for shapes, or the series code for series.
#[utoipa::path(
    patch,
    path = "/api/admin/shapes/{id}",
    tag = "admin",
    params(("id" = String, Path, description = "Series code or shape UUID")),
    request_body(content = UpdateSeriesRequest, description = "Update a series"),
    request_body(content = UpdateShapeRequest, description = "Update a shape"),
    responses(
        (status = 200, description = "The updated series or shape"),
        (status = 400, description = "The request changes nothing, is invalid, or would remove the last default shape", body = ErrorView),
        (status = 401, description = "Not signed in", body = ErrorView),
        (status = 403, description = "Not an administrator", body = ErrorView),
        (status = 404, description = "Not found", body = ErrorView),
        (status = 409, description = "The shape size is taken in the series, or a default shape already exists", body = ErrorView),
        (status = 422, description = "Validation failed", body = ErrorView)
    )
)]
pub async fn update_shape_or_series(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<String>,
    Json(body): Json<serde_json::Value>,
) -> Result<Json<serde_json::Value>, Error> {
    caller.require_admin()?;
    let pool = state.db().pool();

    // Try to parse as UUID (shape) first
    if let Ok(shape_id) = Uuid::parse_str(&id) {
        // Shape update
        let req: UpdateShapeRequest = serde_json::from_value(body)
            .map_err(|_| Error::BadRequest("invalid shape update body"))?;
        if req.size.is_none()
            && req.vcpu.is_none()
            && req.memory_mib.is_none()
            && req.is_default.is_none()
            && req.sort_order.is_none()
        {
            return Err(Error::BadRequest("the request changes nothing"));
        }
        let change = store_shapes::UpdateShape {
            size: req.size,
            vcpu: req.vcpu,
            memory_mib: req.memory_mib,
            is_default: req.is_default,
            sort_order: req.sort_order,
        };
        let shape = store_shapes::update_shape(pool, shape_id, &change)
            .await
            .map_err(map_shape_error)?;
        let body = serde_json::to_value(ShapeView::from(shape))
            .map_err(|e| Error::Internal(format!("failed to encode shape view: {e}")))?;
        Ok(Json(body))
    } else {
        // Series update
        let req: UpdateSeriesRequest = serde_json::from_value(body)
            .map_err(|_| Error::BadRequest("invalid series update body"))?;
        if req.description.is_none() && req.sort_order.is_none() {
            return Err(Error::BadRequest("the request changes nothing"));
        }
        let change = store_shapes::UpdateShapeSeries {
            description: req.description,
            sort_order: req.sort_order,
        };
        let series = store_shapes::update_series(pool, &id, &change)
            .await
            .map_err(map_shape_error)?;
        let with_shapes = store_shapes::ShapeSeriesWithShapes {
            series,
            shapes: vec![],
        };
        let body = serde_json::to_value(ShapeSeriesView::from(with_shapes))
            .map_err(|e| Error::Internal(format!("failed to encode series view: {e}")))?;
        Ok(Json(body))
    }
}

/// `DELETE /api/admin/shapes/{id}` — delete a series or a shape.
///
/// The ID is a UUID for shapes, or the series code for series.
/// A series can only be deleted if it has no shapes.
/// A shape can only be deleted if no VMs use it.
#[utoipa::path(
    delete,
    path = "/api/admin/shapes/{id}",
    tag = "admin",
    params(("id" = String, Path, description = "Series code or shape UUID")),
    responses(
        (status = 204, description = "Deleted"),
        (status = 400, description = "The shape is the last default shape", body = ErrorView),
        (status = 401, description = "Not signed in", body = ErrorView),
        (status = 403, description = "Not an administrator", body = ErrorView),
        (status = 404, description = "Not found", body = ErrorView),
        (status = 409, description = "The series has shapes, or the shape is used by VMs", body = ErrorView)
    )
)]
pub async fn delete_shape_or_series(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<String>,
) -> Result<StatusCode, Error> {
    caller.require_admin()?;
    let pool = state.db().pool();

    // Try to parse as UUID (shape) first
    if let Ok(shape_id) = Uuid::parse_str(&id) {
        store_shapes::delete_shape(pool, shape_id)
            .await
            .map_err(map_shape_error)?;
    } else {
        // Series deletion
        store_shapes::delete_series(pool, &id)
            .await
            .map_err(map_shape_error)?;
    }
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /api/admin/shapes/default` — set the default shape.
#[utoipa::path(
    post,
    path = "/api/admin/shapes/default",
    tag = "admin",
    request_body = SetDefaultShapeRequest,
    responses(
        (status = 200, description = "The new default shape", body = ShapeView),
        (status = 400, description = "The shape cannot be the default (flex)", body = ErrorView),
        (status = 401, description = "Not signed in", body = ErrorView),
        (status = 403, description = "Not an administrator", body = ErrorView),
        (status = 404, description = "Shape not found", body = ErrorView)
    )
)]
pub async fn set_default_shape(
    State(state): State<AppState>,
    caller: Caller,
    Json(body): Json<SetDefaultShapeRequest>,
) -> Result<Json<ShapeView>, Error> {
    caller.require_admin()?;
    let pool = state.db().pool();
    let shape = store_shapes::set_default_shape(pool, body.shape_id)
        .await
        .map_err(map_shape_error)?;
    Ok(Json(ShapeView::from(shape)))
}

/// Maps store shape errors to API errors.
fn map_shape_error(err: store_shapes::Error) -> Error {
    match err {
        store_shapes::Error::SeriesNotFound(_) => Error::NotFound,
        store_shapes::Error::ShapeNotFound(_) => Error::NotFound,
        store_shapes::Error::SeriesCodeTaken(_) => Error::Conflict("series code already exists"),
        store_shapes::Error::ShapeSizeTaken(_, _) => {
            Error::Conflict("shape size already exists in series")
        }
        store_shapes::Error::SeriesHasShapes(_) => {
            Error::Conflict("series has shapes; delete them first")
        }
        store_shapes::Error::ShapeInUse(_) => {
            Error::Conflict("shape is used by VMs; cannot delete")
        }
        store_shapes::Error::InvalidSeriesCode(_) => {
            Error::BadRequest("series code must be a lower-case letter followed by digits")
        }
        store_shapes::Error::InvalidShapeSize(_) => {
            Error::BadRequest("shape size must be lower-case alphanumeric")
        }
        store_shapes::Error::DefaultShapeAlreadySet => {
            Error::Conflict("a default shape already exists")
        }
        store_shapes::Error::DefaultShapeRequired => {
            Error::BadRequest("exactly one default shape is required")
        }
        store_shapes::Error::FlexCannotBeDefault => {
            Error::BadRequest("the flex shape cannot be the default")
        }
        store_shapes::Error::FlexMustBeEmpty => {
            Error::BadRequest("flex shape must have no vCPU or memory")
        }
        store_shapes::Error::NonFlexMustHaveSize => {
            Error::BadRequest("non-flex shape must have vCPU and memory")
        }
        store_shapes::Error::VcpuPositive => Error::BadRequest("vcpu must be positive"),
        store_shapes::Error::MemoryPositive => Error::BadRequest("memory_mib must be positive"),
        store_shapes::Error::Sql(e) => Error::Internal(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn map_shape_errors_to_api_statuses() {
        let cases: Vec<(store_shapes::Error, axum::http::StatusCode)> = vec![
            (
                store_shapes::Error::SeriesNotFound("x".into()),
                axum::http::StatusCode::NOT_FOUND,
            ),
            (
                store_shapes::Error::ShapeNotFound(Uuid::now_v7()),
                axum::http::StatusCode::NOT_FOUND,
            ),
            (
                store_shapes::Error::SeriesCodeTaken("x".into()),
                axum::http::StatusCode::CONFLICT,
            ),
            (
                store_shapes::Error::ShapeSizeTaken("x".into(), "y".into()),
                axum::http::StatusCode::CONFLICT,
            ),
            (
                store_shapes::Error::SeriesHasShapes("x".into()),
                axum::http::StatusCode::CONFLICT,
            ),
            (
                store_shapes::Error::ShapeInUse(Uuid::now_v7()),
                axum::http::StatusCode::CONFLICT,
            ),
            (
                store_shapes::Error::InvalidSeriesCode("x".into()),
                axum::http::StatusCode::BAD_REQUEST,
            ),
            (
                store_shapes::Error::InvalidShapeSize("x".into()),
                axum::http::StatusCode::BAD_REQUEST,
            ),
            (
                store_shapes::Error::DefaultShapeAlreadySet,
                axum::http::StatusCode::CONFLICT,
            ),
            (
                store_shapes::Error::DefaultShapeRequired,
                axum::http::StatusCode::BAD_REQUEST,
            ),
            (
                store_shapes::Error::FlexCannotBeDefault,
                axum::http::StatusCode::BAD_REQUEST,
            ),
            (
                store_shapes::Error::FlexMustBeEmpty,
                axum::http::StatusCode::BAD_REQUEST,
            ),
            (
                store_shapes::Error::NonFlexMustHaveSize,
                axum::http::StatusCode::BAD_REQUEST,
            ),
            (
                store_shapes::Error::VcpuPositive,
                axum::http::StatusCode::BAD_REQUEST,
            ),
            (
                store_shapes::Error::MemoryPositive,
                axum::http::StatusCode::BAD_REQUEST,
            ),
        ];
        for (error, expected) in cases {
            let api_error = map_shape_error(error);
            assert_eq!(api_error.status(), expected, "{api_error:?}");
        }
    }
}
