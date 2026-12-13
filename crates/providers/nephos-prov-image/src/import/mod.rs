//! Project image jobs run the existing verified download, template and test boot.

mod format;
mod ovf;
mod source;
mod test_boot;
#[cfg(test)]
mod tests;

use std::{path::Path, time::Duration};

use pve_client::{Error as PveError, ProjectImage, ProjectImageTransfer, PveClient};
use reqwest::Url;
use sqlx::{Connection, PgConnection, PgPool};
use uuid::Uuid;

use crate::download::{ImageOps, PveImageOps, record_download};
use crate::templates::SharedStorage;
use crate::testboot::{PveOps, TestBootConfig};
use test_boot::{resume_test_boot, test_template};

pub use source::{Source, configured_origin};

/// Queue type and dedupe-key prefix for a project image build.
pub const JOB_TYPE: &str = "image_import";

/// Extracts the build ID from the project import's queue key.
pub fn build_id(key: &str) -> Option<Uuid> {
    let (kind, id) = key.split_once(':')?;
    if kind != JOB_TYPE {
        return None;
    }
    Uuid::parse_str(id).ok()
}

/// Fails a pending URL import once there is no transfer or clone to reconcile.
pub async fn mark_failed(conn: &mut PgConnection, build: Uuid) -> Result<bool, sqlx::Error> {
    let updated = sqlx::query(
        "update image_builds set test_result = 'failed', tested_at = now()
                 where id = $1 and import_url is not null and test_result = 'pending'
                   and import_test_vmid is null
                   and (import_download_node is null or nas_volid is not null)",
    )
    .bind(build)
    .execute(&mut *conn)
    .await?;
    if updated.rows_affected() != 0 {
        return Ok(true);
    }
    sqlx::query_scalar(
        "select not exists (select 1 from image_builds where id = $1 and test_result = 'pending'
             and (import_test_vmid is not null
                  or (import_download_node is not null and nas_volid is null)))",
    )
    .bind(build)
    .fetch_one(conn)
    .await
}

/// Why an image import could not continue.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("database: {0}")]
    Sql(#[from] sqlx::Error),
    #[error("the image test boot was interrupted")]
    InterruptedTestBoot,
    #[error("the source did not serve the declared image format")]
    InvalidSource,
    #[error("the image test clone still requires cleanup")]
    CleanupPending,
    #[error("test VMID allocation: {0}")]
    TestVmid(#[from] nephos_ipam::Error),
    #[error("reading image source: {0}")]
    Probe(reqwest::Error),
    #[error("staging image source: {0}")]
    Stage(#[from] std::io::Error),
    #[error("the image upload may still be copying")]
    CopyPending,
    #[error("the project image build is no longer pending")]
    BuildSettled,
    #[error("the image transfer outcome is unknown: {0}")]
    TransferPending(#[source] PveError),
    #[error("the image transfer failed: {0}")]
    TransferFailed(#[source] PveError),
    #[error("no eligible host has the shared image storage")]
    NoStorage,
    #[error("download or template: {0}")]
    Download(#[from] crate::download::Error),
    #[error("test boot: {0}")]
    TestBoot(#[from] crate::testboot::Error),
}

impl From<reqwest::Error> for Error {
    fn from(error: reqwest::Error) -> Self {
        Self::Probe(error.without_url())
    }
}

/// Worker access to the guarded Proxmox client and the trusted source origin.
pub struct ImportWorker {
    pve: PveClient,
    origin: Url,
    storage: String,
}

impl ImportWorker {
    /// Enables imports only for a deployment with an explicit trusted origin.
    pub fn configured(pve: PveClient) -> Option<Self> {
        Some(Self {
            pve,
            origin: configured_origin()?,
            storage: std::env::var("NEPHOS_IMAGE_IMPORT_STORAGE")
                .ok()
                .filter(|storage| !storage.is_empty())
                .unwrap_or_else(|| "backup-nfs".to_owned()),
        })
    }

    /// Runs one queued build and returns once its test label is terminal.
    pub async fn run(&self, pool: &PgPool, build: Uuid) -> Result<(), Error> {
        // Keep the project lock off the shared pool while Proxmox tasks run.
        let mut conn = PgConnection::connect_with(&pool.connect_options()).await?;
        let mut tx = conn.begin().await?;
        // Serialize a replacement lease with any previous worker still making
        // requests. A dead worker's connection releases the lock.
        sqlx::query("select pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(format!("{JOB_TYPE}:{build}"))
            .execute(&mut *tx)
            .await?;
        let row = sqlx::query_as::<_, (String, String, Option<String>)>(
            "select b.import_url, b.checksum, b.nas_volid from image_builds b
             join image_releases r on r.id = b.release_id join projects p on p.id = r.project_id
             where b.id = $1 and b.import_url is not null and b.test_result = 'pending'
               and (p.deleting_at is null or b.import_test_vmid is not null) for share of p",
        )
        .bind(build)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some((url, checksum, volume)) = row {
            let result = self
                .run_pending(pool, build, &url, &checksum, volume.as_deref())
                .await;
            if let Err(error) = result {
                if matches!(
                    error,
                    Error::Sql(_)
                        | Error::TestVmid(_)
                        | Error::Stage(_)
                        | Error::CopyPending
                        | Error::TransferPending(_)
                        | Error::Download(crate::download::Error::Sql(_))
                ) {
                    return Err(error);
                }
                if matches!(error, Error::TransferFailed(_)) {
                    sqlx::query(
                        "update image_builds set import_download_node = null, import_download_storage = null
                         where id = $1 and nas_volid is null",
                    )
                    .bind(build)
                    .execute(&mut *tx)
                    .await?;
                }
                tracing::warn!(build_id = %build, error = %error, "project image import failed");
                if !mark_failed(&mut tx, build).await? {
                    return Err(error);
                }
            }
        } else if !mark_failed(&mut tx, build).await? {
            return Err(Error::CleanupPending);
        }
        tx.commit().await?;
        Ok(())
    }

    async fn run_pending(
        &self,
        pool: &PgPool,
        build: Uuid,
        url: &str,
        checksum: &str,
        volume: Option<&str>,
    ) -> Result<(), Error> {
        let vmid_min = i32::try_from(self.pve.guard().min_vmid()).map_err(|_| Error::NoStorage)?;
        let config = TestBootConfig {
            vmid_min,
            ..Default::default()
        };
        let vms = PveOps::new(self.pve.clone());
        resume_test_boot(pool, &vms, &config, build).await?;

        let sha256 = checksum
            .strip_prefix("sha256:")
            .ok_or(Error::InvalidSource)?;
        let source = Source::parse(url, sha256, &self.origin).map_err(|_| Error::InvalidSource)?;
        let images = PveImageOps::new(self.pve.clone());
        let storage = volume
            .and_then(|vol| vol.split_once(':'))
            .map_or(self.storage.as_str(), |(storage, _)| storage);
        let directory = std::env::var_os("NEPHOS_IMAGE_IMPORT_DIR").map(std::path::PathBuf::from);
        let (node, storage) =
            download_source(pool, &images, build, &source, storage, directory.as_deref()).await?;
        let node = if volume.is_some() {
            eligible_node(pool, &storage).await?
        } else {
            node
        };
        let shared = SharedStorage {
            node,
            storage,
            vmid_min,
            task_timeout: TASK_TIMEOUT,
        };
        test_template(pool, &images, &vms, &shared, config, build).await
    }
}

const TASK_TIMEOUT: Duration = Duration::from_secs(600);

async fn eligible_node(pool: &PgPool, storage: &str) -> Result<String, Error> {
    sqlx::query_scalar(
        "select h.pve_node from hosts h join host_storages s on s.host_id = h.id
         where s.pve_storage = $1 and not h.maintenance order by h.id limit 1",
    )
    .bind(storage)
    .fetch_optional(pool)
    .await?
    .ok_or(Error::NoStorage)
}

async fn download_source(
    pool: &PgPool,
    images: &dyn ImageOps,
    build: Uuid,
    source: &Source,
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
        staged = Some(source.stage().await?);
        let node = eligible_node(pool, configured_storage).await?;
        (node, configured_storage.to_owned(), None)
    };
    let default_directory = Path::new("/mnt/pve").join(&storage).join("import");
    let directory = directory.unwrap_or(&default_directory);
    let (size, mut staged) = if let Some(size) = size {
        (u64::try_from(size).map_err(|_| Error::InvalidSource)?, None)
    } else {
        let (file, size) = match staged {
            Some(staged) => staged,
            None => source.stage().await?,
        };
        // The target records successful validation and survives a worker crash
        // before Proxmox returns the task ID.
        let pinned = sqlx::query(
            "update image_builds set import_download_node = $2, import_download_storage = $3,
                                     size_bytes = $4
             where id = $1 and test_result = 'pending'",
        )
        .bind(build)
        .bind(&node)
        .bind(&storage)
        .bind(i64::try_from(size).map_err(|_| Error::InvalidSource)?)
        .execute(pool)
        .await?;
        if pinned.rows_affected() == 0 {
            return Err(Error::BuildSettled);
        }
        (size, Some(file))
    };
    let image = ProjectImage {
        node: node.clone(),
        storage: storage.clone(),
        filename: source.filename(build),
        checksum: source.checksum.clone(),
        size,
    };
    let transfer = if fresh && let Some(file) = staged.take() {
        Some(upload(images, &image, file).await?)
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
                    if let Some(file) = staged.take() {
                        break Some(upload(images, &image, file).await?);
                    }
                    let (file, size) = source.stage().await?;
                    if size != image.size {
                        return Err(Error::InvalidSource);
                    }
                    staged = Some(file);
                    // The earlier request can publish a task while restaging.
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
