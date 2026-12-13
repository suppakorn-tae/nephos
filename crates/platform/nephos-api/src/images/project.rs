//! Project-scoped image admission and build status.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use nephos_core::resource::is_valid_name;
use nephos_engine::queue::{NewJob, Queue};
use nephos_prov_image::import::{JOB_TYPE, Source, StagedUpload};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Caller, Error, project_member};

pub(super) const PROJECT_IMAGES: &str = "/api/projects/{project_id}/images";
pub(super) const PROJECT_IMAGE: &str = "/api/projects/{project_id}/images/{image_id}";

/// A named image owned by a project, with the status of its imported build.
#[derive(Debug, Serialize, sqlx::FromRow, ToSchema)]
pub struct ProjectImage {
    /// Image family ID.
    pub id: Uuid,
    /// Project-unique name.
    pub name: String,
    /// Supply this ID when creating a Virtual Machine from a tested build.
    pub build_id: Uuid,
    /// The test-boot result: pending, full, basic or failed.
    pub test_result: String,
}

/// Import a new project image from a direct link on the configured HTTPS origin.
#[derive(Debug, Deserialize, ToSchema)]
pub struct ImportProjectImage {
    /// Project-unique name (lower-case letters, digits and dashes).
    pub name: String,
    /// Direct HTTPS URL with a qcow2, raw, img or OVA extension, free of credentials, query and fragment.
    pub url: String,
    /// The expected SHA-256 digest as 64 hex digits.
    pub sha256: String,
}

const SELECT: &str = "select r.id, r.release as name, b.id as build_id, b.test_result::text
    from image_releases r join image_builds b on b.release_id = r.id
    where r.project_id = $1 and (b.import_url is not null or b.import_upload_format is not null)
      and ($2::uuid is null or r.id = $2)
    order by r.release, b.id";

/// Lists a project's images, including pending and failed imports.
#[utoipa::path(
    get, path = "/api/projects/{project_id}/images", tag = "images",
    params(("project_id" = Uuid, Path, description = "Project ID")),
    responses(
        (status = 200, description = "Project images", body = Vec<ProjectImage>),
        (status = 401, description = "Not signed in", body = crate::auth::ErrorView),
        (status = 404, description = "Project not found", body = crate::auth::ErrorView),
    )
)]
pub async fn list_project_images(
    State(state): State<AppState>,
    caller: Caller,
    Path(project): Path<Uuid>,
) -> Result<Json<Vec<ProjectImage>>, Error> {
    let pool = state.db().pool();
    project_member(pool, &caller, project).await?;
    nephos_store::projects::get_project(pool, project).await?;
    Ok(Json(
        sqlx::query_as(SELECT)
            .bind(project)
            .bind(None::<Uuid>)
            .fetch_all(pool)
            .await?,
    ))
}

/// Gets a single project's image and its current test-boot result.
#[utoipa::path(
    get, path = "/api/projects/{project_id}/images/{image_id}", tag = "images",
    params(("project_id" = Uuid, Path, description = "Project ID"), ("image_id" = Uuid, Path, description = "Image ID")),
    responses(
        (status = 200, description = "Project image", body = ProjectImage),
        (status = 401, description = "Not signed in", body = crate::auth::ErrorView),
        (status = 404, description = "Project or image not found", body = crate::auth::ErrorView),
    )
)]
pub async fn get_project_image(
    State(state): State<AppState>,
    caller: Caller,
    Path((project, image)): Path<(Uuid, Uuid)>,
) -> Result<Json<ProjectImage>, Error> {
    let pool = state.db().pool();
    project_member(pool, &caller, project).await?;
    Ok(Json(
        sqlx::query_as(SELECT)
            .bind(project)
            .bind(image)
            .fetch_optional(pool)
            .await?
            .ok_or(Error::NotFound)?,
    ))
}

/// Queues an import. The same project, name, URL and checksum return the existing build.
#[utoipa::path(
    post, path = "/api/projects/{project_id}/images", tag = "images",
    params(("project_id" = Uuid, Path, description = "Project ID")),
    request_body = ImportProjectImage,
    responses(
        (status = 202, description = "Import accepted or already submitted", body = ProjectImage),
        (status = 400, description = "Invalid image input or URL imports disabled", body = crate::auth::ErrorView),
        (status = 401, description = "Not signed in", body = crate::auth::ErrorView),
        (status = 403, description = "Project write access required", body = crate::auth::ErrorView),
        (status = 404, description = "Project not found", body = crate::auth::ErrorView),
        (status = 409, description = "Name already in use or project is deleting", body = crate::auth::ErrorView),
    )
)]
pub async fn import_project_image(
    State(state): State<AppState>,
    caller: Caller,
    Path(project): Path<Uuid>,
    Json(body): Json<ImportProjectImage>,
) -> Result<(StatusCode, Json<ProjectImage>), Error> {
    let pool = state.db().pool();
    authorize_submission(pool, &caller, project, &body.name).await?;
    let origin = state
        .image_import_origin
        .as_ref()
        .ok_or(Error::BadRequest("URL image imports are disabled"))?;
    let source = Source::parse(&body.url, &body.sha256, origin).map_err(Error::BadRequest)?;
    let image = submit(pool, project, &body.name, Submission::Url(source)).await?;
    Ok((StatusCode::ACCEPTED, Json(image)))
}

pub(super) async fn authorize_submission(
    pool: &PgPool,
    caller: &Caller,
    project: Uuid,
    name: &str,
) -> Result<(), Error> {
    project_member(pool, caller, project)
        .await?
        .require_write()?;
    if !is_valid_name(name) {
        return Err(Error::BadRequest(
            "use a project image name with lower-case letters, digits and dashes",
        ));
    }
    Ok(())
}

pub(super) enum Submission {
    Url(Source),
    Upload(StagedUpload),
}

pub(super) async fn submit(
    pool: &PgPool,
    project: Uuid,
    name: &str,
    submission: Submission,
) -> Result<ProjectImage, Error> {
    let (url, format, checksum) = match &submission {
        Submission::Url(source) => (
            Some(source.url().to_owned()),
            None,
            source.stored_checksum(),
        ),
        Submission::Upload(upload) => (None, Some(upload.format()), upload.stored_checksum()),
    };
    let mut tx = pool.begin().await?;
    nephos_store::projects::lock_for_resource_write(&mut tx, project).await?;
    let created: Option<Uuid> = sqlx::query_scalar(
        "insert into image_releases (project_id, distro, release, display_name, offered)
         values ($1, 'custom', $2, $2, true)
         on conflict (source_id, project_id, release) do nothing returning id",
    )
    .bind(project)
    .bind(name)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(id) = created {
        let (reason, oid, size) = match submission {
            Submission::Url(_) => ("manual", None, None),
            Submission::Upload(upload) => {
                let size = upload.size();
                let oid = upload
                    .store(&mut tx)
                    .await
                    .map_err(|e| Error::Internal(e.to_string()))?;
                ("upload", Some(oid), Some(size))
            }
        };
        let build_id: Uuid = sqlx::query_scalar(
            "insert into image_builds (release_id, serial, reason, checksum, import_url,
                                       import_upload_format, import_upload_oid, size_bytes)
             values ($1, $1::uuid::text, $2::build_reason, $3, $4, $5, $6, $7) returning id",
        )
        .bind(id)
        .bind(reason)
        .bind(&checksum)
        .bind(&url)
        .bind(format)
        .bind(oid)
        .bind(size)
        .fetch_one(&mut *tx)
        .await?;
        Queue::new(pool)
            .enqueue_in(
                &mut tx,
                &NewJob::new(JOB_TYPE, format!("{JOB_TYPE}:{build_id}")),
            )
            .await
            .map_err(|error| Error::Internal(error.to_string()))?;
    }
    let image = sqlx::query_as(
        "select r.id, r.release as name, b.id as build_id, b.test_result::text
         from image_releases r join image_builds b on b.release_id = r.id
         where r.project_id = $1 and r.release = $2 and b.checksum = $3
           and b.import_url is not distinct from $4
           and b.import_upload_format is not distinct from $5",
    )
    .bind(project)
    .bind(name)
    .bind(&checksum)
    .bind(url)
    .bind(format)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(Error::Conflict("the project image name is already in use"))?;
    tx.commit().await?;
    Ok(image)
}
