//! Accepts a streamed disk image for the project image build queue.

use std::path::Path as FsPath;
use std::time::Duration;

use axum::{
    Json,
    body::Body,
    extract::{
        Path, Query, State,
        rejection::{PathRejection, QueryRejection},
    },
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use futures::TryStreamExt;
use nephos_prov_image::import::{Error as ImportError, MAX_SOURCE_BYTES, StagedUpload};
use serde::Deserialize;
use utoipa::openapi::schema::{KnownFormat, ObjectBuilder, Schema, SchemaFormat, Type};
use uuid::Uuid;

use crate::{
    AppState,
    auth::{Caller, Error, ErrorView},
};

use super::project::{ProjectImage, Submission, authorize_submission, submit};

pub(super) const PROJECT_IMAGE_UPLOAD: &str = "/api/projects/{project_id}/images/upload";
const RECEIVE_TIMEOUT: Duration = Duration::from_secs(600);
const ADMISSION_TIMEOUT: Duration = Duration::from_secs(600);

/// Project image metadata supplied alongside the raw image body.
#[derive(Deserialize)]
pub struct UploadQuery {
    name: String,
    format: String,
    login_user: Option<String>,
}

struct UploadBody;

impl utoipa::ToSchema for UploadBody {}

impl utoipa::PartialSchema for UploadBody {
    fn schema() -> utoipa::openapi::RefOr<Schema> {
        ObjectBuilder::new()
            .schema_type(Type::String)
            .format(Some(SchemaFormat::KnownFormat(KnownFormat::Binary)))
            .into()
    }
}

/// Uploads a project image and queues the shared import and test-boot job.
#[utoipa::path(
    post, path = "/api/projects/{project_id}/images/upload", tag = "images",
    params(
        ("project_id" = Uuid, Path, description = "Project ID"),
        ("name" = String, Query, description = "Project-unique name (lower-case letters, digits and dashes)"),
        ("format" = String, Query, description = "Image format: qcow2, raw, img or ova"),
        ("login_user" = Option<String>, Query, description = "Default login user for this image (custom images ask for one on upload)"),
    ),
    request_body(content = inline(UploadBody), content_type = "application/octet-stream", description = "Image bytes, up to 32 GiB subject to the deployment's upload budget"),
    responses(
        (status = 202, description = "Upload accepted or already submitted", body = ProjectImage),
        (status = 400, description = "Invalid upload input, image format or body", body = ErrorView),
        (status = 401, description = "Not signed in", body = ErrorView),
        (status = 403, description = "Project write access required", body = ErrorView),
        (status = 404, description = "Project not found", body = ErrorView),
        (status = 408, description = "Image receipt or admission timed out", body = ErrorView),
        (status = 409, description = "Name already in use, project is deleting, or upload staging is busy or full", body = ErrorView),
        (status = 413, description = "Image exceeds the upload limit", body = ErrorView),
        (status = 415, description = "Expected application/octet-stream", body = ErrorView),
        (status = 503, description = "Upload staging is disabled", body = ErrorView),
    )
)]
pub async fn upload_project_image(
    State(state): State<AppState>,
    caller: Caller,
    project: Result<Path<Uuid>, PathRejection>,
    query: Result<Query<UploadQuery>, QueryRejection>,
    headers: HeaderMap,
    body: Body,
) -> Result<(StatusCode, Json<ProjectImage>), Response> {
    let Path(project) =
        project.map_err(|_| Error::BadRequest("project_id must be a UUID").into_response())?;
    let Query(query) = query.map_err(|_| {
        Error::BadRequest("provide the image name and format as query parameters").into_response()
    })?;
    let pool = state.db().pool();
    authorize_submission(pool, &caller, project, &query.name)
        .await
        .map_err(IntoResponse::into_response)?;
    if !headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.eq_ignore_ascii_case("application/octet-stream"))
    {
        return Err(upload_response(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "send image bytes as application/octet-stream",
        ));
    }
    let budget = state.image_import.upload_budget.ok_or_else(|| {
        upload_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "image upload staging is disabled",
        )
    })?;
    let limit = MAX_SOURCE_BYTES.min(budget as u64);
    // Limit staged files and database copies without waiting for a slot while
    // holding either a file or a connection.
    let _permit =
        state.image_import.upload_slot.try_acquire().map_err(|_| {
            Error::Conflict("image upload staging is busy, try again").into_response()
        })?;
    let upload = receive_upload(
        &query.format,
        body,
        limit,
        &std::env::temp_dir(),
        RECEIVE_TIMEOUT,
    )
    .await?;
    let image = tokio::time::timeout(
        ADMISSION_TIMEOUT,
        submit(
            pool,
            &caller,
            project,
            &query.name,
            Submission::Upload {
                upload,
                budget,
                login_user: query.login_user,
            },
        ),
    )
    .await
    .map_err(|_| upload_response(StatusCode::REQUEST_TIMEOUT, "image admission timed out"))?
    .map_err(IntoResponse::into_response)?;
    Ok((StatusCode::ACCEPTED, Json(image)))
}

pub(super) async fn receive_upload(
    format: &str,
    body: Body,
    limit: u64,
    directory: &FsPath,
    deadline: Duration,
) -> Result<StagedUpload, Response> {
    let stream = body.into_data_stream().map_err(|_| ImportError::UploadBody);
    tokio::time::timeout(
        deadline,
        StagedUpload::receive(format, stream, limit, directory),
    )
    .await
    .map_err(|_| upload_response(StatusCode::REQUEST_TIMEOUT, "image receipt timed out"))?
    .map_err(|error| match error {
        ImportError::SizeLimit => upload_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            "the project image exceeds the upload limit",
        ),
        ImportError::InvalidSource => {
            Error::BadRequest("send a valid qcow2, raw, img or ova image").into_response()
        }
        ImportError::UploadBody => {
            Error::BadRequest("the upload body could not be read").into_response()
        }
        other => Error::Internal(other.to_string()).into_response(),
    })
}

fn upload_response(status: StatusCode, message: &str) -> Response {
    (
        status,
        Json(ErrorView {
            error: message.to_owned(),
        }),
    )
        .into_response()
}
