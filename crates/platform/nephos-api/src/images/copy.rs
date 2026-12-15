//! Administrator admission for a shared catalog copy.

use axum::Json;
use axum::extract::{Path, State, rejection::JsonRejection};
use axum::http::StatusCode;
use nephos_core::resource::is_valid_name;
use nephos_engine::queue::{NewJob, Queue};
use nephos_prov_image::import::{JOB_TYPE, catalog_copy};
use serde::Deserialize;
use utoipa::ToSchema;
use uuid::Uuid;

use super::project::ProjectImage;
use crate::AppState;
use crate::auth::{Caller, Error};

pub(super) const PATH: &str = "/api/projects/{project_id}/images/builds/{build_id}/copy-to-catalog";

/// Destination of a copy into the shared catalog.
#[derive(Deserialize, ToSchema)]
pub(crate) struct CopyImageRequest {
    /// Unique shared catalog name (lower-case letters, digits and dashes).
    name: String,
}

/// Queues a full copy of a tested project image under a shared catalog name.
#[utoipa::path(
    post, path = "/api/projects/{project_id}/images/builds/{build_id}/copy-to-catalog", tag = "images",
    params(("project_id" = Uuid, Path, description = "Source project ID"),
           ("build_id" = Uuid, Path, description = "Source image build ID")),
    request_body = CopyImageRequest,
    responses(
        (status = 202, description = "Copy accepted or already submitted", body = ProjectImage),
        (status = 400, description = "Invalid copy request", body = crate::auth::ErrorView),
        (status = 401, description = "Not signed in", body = crate::auth::ErrorView),
        (status = 403, description = "Administrator access required", body = crate::auth::ErrorView),
        (status = 404, description = "Project image build not found", body = crate::auth::ErrorView),
        (status = 409, description = "Build is unavailable or the catalog name is in use", body = crate::auth::ErrorView),
    )
)]
pub(crate) async fn copy_project_image(
    State(state): State<AppState>,
    caller: Caller,
    Path((project, source)): Path<(Uuid, Uuid)>,
    body: Result<Json<CopyImageRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<ProjectImage>), Error> {
    caller.require_admin()?;
    let Json(body) = body.map_err(|_| Error::BadRequest("provide a shared catalog name"))?;
    if !is_valid_name(&body.name) {
        return Err(Error::BadRequest(
            "use a shared catalog name with lower-case letters, digits and dashes",
        ));
    }

    let pool = state.db().pool();
    let mut tx = pool.begin().await?;
    let copy = catalog_copy::admit(&mut tx, project, source, &body.name)
        .await
        .map_err(|error| match error {
            catalog_copy::AdmissionError::Sql(error) => Error::from(error),
            catalog_copy::AdmissionError::NotFound => Error::NotFound,
            catalog_copy::AdmissionError::Unavailable => {
                Error::Conflict("the source build is unavailable for copying")
            }
            catalog_copy::AdmissionError::NameTaken => {
                Error::Conflict("the shared catalog name is already in use")
            }
        })?;
    if copy.created {
        Queue::new(pool)
            .enqueue_in(
                &mut tx,
                &NewJob::new(JOB_TYPE, format!("{JOB_TYPE}:{}", copy.build_id)),
            )
            .await
            .map_err(|error| Error::Internal(error.to_string()))?;
    }
    tx.commit().await?;
    Ok((
        StatusCode::ACCEPTED,
        Json(ProjectImage {
            id: copy.release_id,
            name: body.name,
            build_id: copy.build_id,
            test_result: copy.test_result,
        }),
    ))
}
