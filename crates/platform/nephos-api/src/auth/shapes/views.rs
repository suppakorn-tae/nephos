//! The shape and series view types the API returns, with their store conversions.

use nephos_store::shapes as store_shapes;
use serde::Serialize;
use utoipa::ToSchema;
use uuid::Uuid;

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
