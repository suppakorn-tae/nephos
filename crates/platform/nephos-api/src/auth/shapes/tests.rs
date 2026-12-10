//! Unit tests for the admin shapes error mapping.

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
