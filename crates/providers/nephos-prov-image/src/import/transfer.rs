//! Selects a host and reconciles the pinned transfer of a staged project image.

use std::path::Path;

use pve_client::{ProjectImage, ProjectImageTransfer};

use crate::download::{ImageOps, record_download};

use super::*;

#[async_trait::async_trait]
pub(super) trait TransferSource: Sync {
    fn filename(&self, build: Uuid) -> String;
    fn checksum(&self) -> &crate::download::Checksum;
    async fn stage(&self, pool: &PgPool) -> Result<(tokio::fs::File, u64), Error>;
}

#[async_trait::async_trait]
impl TransferSource for Source {
    fn filename(&self, build: Uuid) -> String {
        self.filename(build)
    }

    fn checksum(&self) -> &crate::download::Checksum {
        &self.checksum
    }

    async fn stage(&self, _pool: &PgPool) -> Result<(tokio::fs::File, u64), Error> {
        self.stage().await
    }
}

pub(super) fn filename(build: Uuid, format: &str) -> String {
    format!("nephos-{build}.{format}")
}

pub(super) async fn eligible_node(
    pool: &PgPool,
    images: &dyn ImageOps,
    storage: &str,
    preferred: Option<&str>,
) -> Result<String, Error> {
    let online = images
        .online_nodes()
        .await
        .map_err(Error::TransferPending)?;
    sqlx::query_scalar(
        "select h.pve_node from hosts h join host_storages s on s.host_id = h.id
         where s.pve_storage = $1 and not h.maintenance and h.pve_node = any($2)
         order by (h.pve_node = $3) desc, h.id limit 1",
    )
    .bind(storage)
    .bind(online)
    .bind(preferred)
    .fetch_optional(pool)
    .await?
    .ok_or(Error::NoStorage)
}

pub(super) async fn download_source(
    pool: &PgPool,
    images: &dyn ImageOps,
    build: Uuid,
    source: &dyn TransferSource,
    configured_storage: &str,
    directory: Option<&Path>,
) -> Result<(String, String), Error> {
    let target: Option<(String, String, Option<i64>)> = sqlx::query_as(
        "select import_download_node, import_download_storage, size_bytes from image_builds
         where id = $1 and import_download_node is not null",
    )
    .bind(build)
    .fetch_optional(pool)
    .await?;
    let fresh = target.is_none();
    let mut staged = None;
    let (node, storage, size) = if let Some(target) = target {
        target
    } else {
        staged = Some(source.stage(pool).await?);
        let node = eligible_node(pool, images, configured_storage, None).await?;
        (node, configured_storage.to_owned(), None)
    };
    let default_directory = Path::new("/mnt/pve").join(&storage).join("import");
    let directory = directory.unwrap_or(&default_directory);
    let (size, mut staged) = if let Some(size) = size {
        (u64::try_from(size).map_err(|_| Error::InvalidSource)?, None)
    } else {
        let (file, size) = match staged {
            Some(staged) => staged,
            None => source.stage(pool).await?,
        };
        // The target records successful validation and survives a worker crash
        // before Proxmox returns the task ID.
        let mut tx = pool.begin().await?;
        if !lock_import_project(&mut tx, build).await? {
            return Err(Error::BuildSettled);
        }
        let pinned = sqlx::query(
            "update image_builds set import_download_node = $2, import_download_storage = $3,
                                     size_bytes = $4
             where id = $1 and test_result = 'pending'",
        )
        .bind(build)
        .bind(&node)
        .bind(&storage)
        .bind(i64::try_from(size).map_err(|_| Error::InvalidSource)?)
        .execute(&mut *tx)
        .await?;
        if pinned.rows_affected() == 0 {
            return Err(Error::BuildSettled);
        }
        tx.commit().await?;
        (size, Some(Ok(file)))
    };
    let image = ProjectImage {
        node: node.clone(),
        storage: storage.clone(),
        filename: source.filename(build),
        checksum: source.checksum().clone(),
        size,
    };
    let transfer = if fresh && let Some(file) = staged.take() {
        Some(upload(images, &image, file?).await?)
    } else {
        loop {
            match images
                .project_image_transfer(&image, directory)
                .await
                .map_err(Error::TransferPending)?
            {
                ProjectImageTransfer::Ready => break None,
                ProjectImageTransfer::Downloading(task) => break Some(task),
                ProjectImageTransfer::Copying => return Err(Error::CopyPending),
                ProjectImageTransfer::Missing => {
                    let mut tx = pool.begin().await?;
                    let active = lock_import_project(&mut tx, build).await?;
                    tx.commit().await?;
                    if !active {
                        return Err(Error::TransferMissing);
                    }
                    if let Some(result) = staged.take() {
                        break Some(upload(images, &image, result?).await?);
                    }
                    staged = Some(match source.stage(pool).await {
                        Ok((file, size)) if size == image.size => Ok(file),
                        Ok(_) | Err(Error::InvalidSource) => Err(Error::TransferMissing),
                        Err(error) => return Err(error),
                    });
                    // The earlier request can publish a task while restaging,
                    // even if the origin now returns a permanent error.
                }
            }
        }
    };
    if let Some(task) = transfer {
        images
            .wait_task(&task, TASK_TIMEOUT)
            .await
            .map_err(|error| match error {
                PveError::TaskFailed { .. } => Error::TransferFailed(error),
                _ => Error::TransferPending(error),
            })?;
        if !image
            .verify_file(directory)
            .await
            .map_err(Error::TransferPending)?
        {
            return Err(Error::TransferPending(PveError::Decode(
                "stored project image size or SHA-256 does not match the staged file".into(),
            )));
        }
    }
    record_download(pool, build, &image.volume_id(), &image.checksum).await?;
    Ok((node, storage))
}

async fn upload(
    images: &dyn ImageOps,
    image: &ProjectImage,
    file: tokio::fs::File,
) -> Result<pve_client::Upid, Error> {
    images
        .upload_project_image(image, file, TASK_TIMEOUT)
        .await
        .map_err(|error| match error {
            PveError::Config(_)
            | PveError::Api {
                status: 400 | 401 | 403 | 404 | 413 | 415,
                ..
            } => Error::TransferFailed(error),
            _ => Error::TransferPending(error),
        })
}
