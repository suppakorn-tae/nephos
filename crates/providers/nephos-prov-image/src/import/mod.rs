//! Project image jobs run the existing verified download, template and test boot.

mod format;
mod ovf;
mod source;
mod test_boot;
#[cfg(test)]
mod tests;

use std::time::Duration;

use pve_client::PveClient;
use reqwest::Url;
use sqlx::{Connection, PgConnection, PgPool};
use uuid::Uuid;

use crate::download::{DownloadRequest, ImageOps, PveImageOps, download_build};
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

/// Fails a pending URL import when no test clone needs cleanup.
/// Returns false while a clone reservation still requires recovery.
pub async fn mark_failed(conn: &mut PgConnection, build: Uuid) -> Result<bool, sqlx::Error> {
    let updated = sqlx::query(
        "update image_builds set test_result = 'failed', tested_at = now()
                 where id = $1 and import_url is not null and test_result = 'pending'
                   and import_test_vmid is null",
    )
    .bind(build)
    .execute(&mut *conn)
    .await?;
    if updated.rows_affected() != 0 {
        return Ok(true);
    }
    sqlx::query_scalar(
        "select not exists (select 1 from image_builds where id = $1 and import_test_vmid is not null)",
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
                        | Error::Download(crate::download::Error::Sql(_))
                ) {
                    return Err(error);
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
        let images = PveImageOps::for_project_import(self.pve.clone());
        let (node, storage) = if let Some((storage, _)) = volume.and_then(|vol| vol.split_once(':'))
        {
            (eligible_node(pool, storage).await?, storage.to_owned())
        } else {
            download_source(pool, &images, build, &source, &self.storage).await?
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
) -> Result<(String, String), Error> {
    let target: Option<(String, String)> = sqlx::query_as(
        "select import_download_node, import_download_storage from image_builds
         where id = $1 and import_download_node is not null",
    )
    .bind(build)
    .fetch_optional(pool)
    .await?;
    let (node, storage) = if let Some(target) = target {
        target
    } else {
        source.validate().await?;
        let node = eligible_node(pool, configured_storage).await?;
        // The target records successful validation and survives a worker crash
        // before Proxmox returns the task ID.
        sqlx::query(
            "update image_builds set import_download_node = $2, import_download_storage = $3
             where id = $1",
        )
        .bind(build)
        .bind(&node)
        .bind(configured_storage)
        .execute(pool)
        .await?;
        (node, configured_storage.to_owned())
    };
    download_build(
        pool,
        images,
        &DownloadRequest {
            build_id: build,
            node: node.clone(),
            storage: storage.clone(),
            url: source.url().to_owned(),
            filename: source.filename(build),
            checksum: source.checksum.clone(),
            timeout: TASK_TIMEOUT,
        },
    )
    .await?;
    Ok((node, storage))
}
