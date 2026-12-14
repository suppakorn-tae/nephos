//! Project image jobs run the existing verified download, template and test boot.

mod format;
mod ovf;
mod save;
mod source;
mod test_boot;
#[cfg(test)]
mod tests;
mod transfer;
mod upload;

use std::{path::PathBuf, time::Duration};

use pve_client::{Error as PveError, PveClient};
use reqwest::Url;
use sqlx::{Connection, PgConnection, PgPool};
use uuid::Uuid;

use crate::download::{Error as DownloadError, PveImageOps};
use crate::templates::SharedStorage;
use crate::testboot::{PveOps, TestBootConfig};
use test_boot::{resume_test_boot, test_template};
use transfer::{TransferSource, download_source, eligible_node};
use upload::{StoredUpload, upload_checksum};

pub use save::{SaveError, SaveRequest};
pub use source::{MAX_SOURCE_BYTES, Source, configured_origin};
pub use upload::StagedUpload;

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

/// Fails a pending project image once there is no transfer or clone to reconcile.
pub async fn mark_failed(conn: &mut PgConnection, build: Uuid) -> Result<bool, sqlx::Error> {
    let updated = sqlx::query(
        "update image_builds set test_result = 'failed', tested_at = now()
                 where id = $1 and (import_url is not null or import_upload_format is not null
                     or (reason = 'saved_vm' and template_vmid is null))
                   and test_result = 'pending'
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
        "select not exists (select 1 from image_builds where id = $1 and (
              (reason = 'saved_vm' and template_vmid is not null and test_result in ('pending', 'failed'))
              or (test_result = 'pending' and (import_test_vmid is not null
                   or (import_download_node is not null and nas_volid is null)))))",
    )
    .bind(build)
    .fetch_one(conn)
    .await
}

/// Why an image import could not continue.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("saving a VM image: {0}")]
    Save(#[from] SaveError),
    #[error("database: {0}")]
    Sql(#[from] sqlx::Error),
    #[error("the image test boot was interrupted")]
    InterruptedTestBoot,
    #[error("the source did not serve the declared image format")]
    InvalidSource,
    #[error("the project image exceeds the upload limit")]
    SizeLimit,
    #[error("the upload body could not be read")]
    UploadBody,
    #[error("the image test clone still requires cleanup")]
    CleanupPending,
    #[error("test VMID allocation: {0}")]
    TestVmid(#[from] nephos_ipam::Error),
    #[error("reading image source: {0}")]
    Probe(reqwest::Error),
    #[error("image source temporarily unavailable: {0}")]
    SourceUnavailable(reqwest::StatusCode),
    #[error("staging image source: {0}")]
    Stage(#[from] std::io::Error),
    #[error("the image upload may still be copying")]
    CopyPending,
    #[error("the project image build is no longer pending")]
    BuildSettled,
    #[error("the image transfer outcome is unknown: {0}")]
    TransferPending(#[source] PveError),
    #[error("the pinned transfer is missing and the source is no longer usable")]
    TransferMissing,
    #[error("the cluster is read-only")]
    ReadOnly,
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

#[derive(sqlx::FromRow)]
struct PendingImport {
    import_url: Option<String>,
    import_upload_format: Option<String>,
    import_upload_oid: Option<sqlx::postgres::types::Oid>,
    size_bytes: Option<i64>,
    checksum: String,
    nas_volid: Option<String>,
}

impl PendingImport {
    fn source(&self, origin: Option<&Url>) -> Result<Box<dyn TransferSource + Send>, Error> {
        let sha256 = self
            .checksum
            .strip_prefix("sha256:")
            .ok_or(Error::InvalidSource)?;
        if let Some(url) = &self.import_url {
            return Ok(Box::new(
                Source::from_stored(url, sha256, origin).map_err(|_| Error::InvalidSource)?,
            ));
        }
        Ok(Box::new(StoredUpload {
            format: self
                .import_upload_format
                .clone()
                .ok_or(Error::InvalidSource)?,
            oid: self.import_upload_oid.ok_or(Error::InvalidSource)?,
            size: self.size_bytes.ok_or(Error::InvalidSource)?,
            checksum: upload_checksum(sha256)?,
        }))
    }
}

/// Worker access to the guarded Proxmox client and the optional trusted URL origin.
pub struct ImportWorker {
    pve: PveClient,
    origin: Option<Url>,
    storage: String,
    directory: Option<PathBuf>,
}

impl ImportWorker {
    /// Enables project uploads and reads the trusted origin for optional URL imports.
    pub fn configured(pve: PveClient) -> Option<Self> {
        Some(Self {
            pve: pve.with_write_quorum(),
            origin: configured_origin(),
            storage: std::env::var("NEPHOS_IMAGE_IMPORT_STORAGE")
                .ok()
                .filter(|storage| !storage.is_empty())
                .unwrap_or_else(|| "backup-nfs".to_owned()),
            directory: std::env::var_os("NEPHOS_IMAGE_IMPORT_DIR").map(PathBuf::from),
        })
    }

    /// Runs one queued build and returns once its test label is terminal.
    pub async fn run(&self, pool: &PgPool, build: Uuid) -> Result<(), Error> {
        // Keep the lease serialization lock off the shared pool.
        let mut conn = PgConnection::connect_with(&pool.connect_options()).await?;
        let mut tx = conn.begin().await?;
        // Serialize a replacement lease with any previous worker still making
        // requests. A dead worker's connection releases the lock.
        sqlx::query("select pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(format!("{JOB_TYPE}:{build}"))
            .execute(&mut *tx)
            .await?;
        if self.run_saved(pool, build).await? {
            tx.commit().await?;
            return Ok(());
        }
        let row = sqlx::query_as::<_, PendingImport>(
            "select b.import_url, b.import_upload_format, b.import_upload_oid, b.size_bytes,
                    b.checksum, b.nas_volid from image_builds b
             join image_releases r on r.id = b.release_id join projects p on p.id = r.project_id
             where b.id = $1 and (b.import_url is not null or b.import_upload_format is not null)
               and b.test_result = 'pending'
               and (p.deleting_at is null or b.import_test_vmid is not null
                 or b.template_vmid is not null or b.import_download_node is not null)",
        )
        .bind(build)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(row) = row {
            let result = self.run_pending(pool, build, &row).await;
            if let Err(error) = result {
                // Quorum can disappear after the last check and before a
                // request or its background task reports a refusal.
                if matches!(
                    error,
                    Error::Download(DownloadError::Pve(
                        PveError::Api { .. } | PveError::TaskFailed { .. }
                    )) | Error::TransferFailed(PveError::Api { .. } | PveError::TaskFailed { .. })
                        | Error::TestBoot(crate::testboot::Error::Pve(
                            PveError::Api { .. } | PveError::TaskFailed { .. }
                        ))
                ) && !self
                    .pve
                    .cluster_status()
                    .await
                    .is_ok_and(|status| status.quorate)
                {
                    return Err(Error::ReadOnly);
                }
                settle_error(&mut tx, build, error).await?;
            }
        } else if !mark_failed(&mut tx, build).await?
            && sqlx::query_scalar::<_, bool>(
                "select exists(select 1 from image_builds where id = $1 and test_result = 'pending')",
            )
            .bind(build)
            .fetch_one(&mut *tx)
            .await?
        {
            return Err(Error::CleanupPending);
        }
        tx.commit().await?;
        Ok(())
    }

    async fn run_pending(
        &self,
        pool: &PgPool,
        build: Uuid,
        row: &PendingImport,
    ) -> Result<(), Error> {
        let vmid_min = i32::try_from(self.pve.guard().min_vmid()).map_err(|_| Error::NoStorage)?;
        let config = TestBootConfig {
            vmid_min,
            ..Default::default()
        };
        let vms = PveOps::new(self.pve.clone());
        if resume_test_boot(pool, &vms, &config, build).await? {
            return Ok(());
        }

        let source = row.source(self.origin.as_ref())?;
        let images = PveImageOps::new(self.pve.clone());
        let storage = row
            .nas_volid
            .as_deref()
            .and_then(|vol| vol.split_once(':'))
            .map_or(self.storage.as_str(), |(storage, _)| storage);
        let (node, storage) = download_source(
            pool,
            &images,
            build,
            &*source,
            storage,
            self.directory.as_deref(),
        )
        .await?;
        let shared = SharedStorage {
            node: self
                .template_node(pool, &images, build, &node, &storage)
                .await?,
            storage,
            vmid_min,
            task_timeout: TASK_TIMEOUT,
        };
        test_template(pool, &images, &vms, &shared, config, build).await
    }

    async fn template_node(
        &self,
        pool: &PgPool,
        images: &PveImageOps,
        build: Uuid,
        pinned: &str,
        storage: &str,
    ) -> Result<String, Error> {
        let node = eligible_node(pool, images, storage, Some(pinned)).await?;
        if node != pinned {
            // A prior create may still be active on the previous host before
            // the VM is visible in the pool. Keep checking that host until it settles.
            let creating: Option<i32> = sqlx::query_scalar(
                "select template_vmid from image_builds where id = $1 and template_vmid is not null
                 and template_create_token is not null and template_created_at is null",
            )
            .bind(build)
            .fetch_optional(pool)
            .await?;
            if let Some(vmid) = creating {
                let vmid =
                    u32::try_from(vmid).map_err(|_| crate::testboot::Error::BadVmid(vmid))?;
                if self
                    .pve
                    .node_has_active_vm_mutations(pinned, vmid)
                    .await
                    .map_err(Error::TransferPending)?
                {
                    return Err(Error::TransferPending(PveError::Locked {
                        vmid,
                        lock: "active task".into(),
                    }));
                }
            }
            sqlx::query("update image_builds set import_download_node = $2 where id = $1 and test_result = 'pending'")
                .bind(build)
                .bind(&node)
                .execute(pool)
                .await?;
        }
        Ok(node)
    }
}

const TASK_TIMEOUT: Duration = Duration::from_secs(600);

async fn settle_error(conn: &mut PgConnection, build: Uuid, error: Error) -> Result<(), Error> {
    use crate::testboot::Error as BootError;
    match error {
        Error::ReadOnly
        | Error::TransferPending(PveError::ReadOnly | PveError::QuorumUnavailable(_))
        | Error::Download(DownloadError::Pve(
            PveError::ReadOnly | PveError::QuorumUnavailable(_),
        ))
        | Error::TestBoot(BootError::Pve(PveError::ReadOnly | PveError::QuorumUnavailable(_))) => {
            return Err(Error::ReadOnly);
        }
        Error::TestBoot(BootError::Pve(
            ref recovery @ (PveError::RecoveryUnavailable { .. }
            | PveError::RecoveryBlocked { .. }
            | PveError::OperatorLockRequired { .. }),
        )) => {
            sqlx::query(
                "update image_builds set test_result = 'failed', tested_at = now()
                 where id = $1 and test_result = 'pending' and import_test_vmid is not null",
            )
            .bind(build)
            .execute(&mut *conn)
            .await?;
            tracing::warn!(build_id = %build, reason = %recovery, "project image recovery requires operator action");
            return Ok(());
        }
        Error::Sql(_)
        | Error::TestVmid(_)
        | Error::Stage(_)
        | Error::Probe(_)
        | Error::SourceUnavailable(_)
        | Error::CopyPending
        | Error::TransferPending(_)
        | Error::NoStorage
        | Error::Download(DownloadError::Sql(_) | DownloadError::Ipam(_)) => {
            return Err(error);
        }
        Error::Download(DownloadError::Pve(
            PveError::TaskTimeout { .. }
            | PveError::Locked { .. }
            | PveError::Transport(_)
            | PveError::Decode(_)
            | PveError::InvalidUpid(_)
            | PveError::Api {
                status: 500..=599, ..
            },
        )) => return Err(error),
        Error::TransferFailed(_) | Error::TransferMissing => {
            sqlx::query(
                "update image_builds set import_download_node = null, import_download_storage = null
                 where id = $1 and nas_volid is null and test_result = 'pending'",
            )
            .bind(build)
            .execute(&mut *conn)
            .await?;
        }
        _ => {}
    }
    tracing::warn!(build_id = %build, error = %error, "project image import failed");
    if mark_failed(conn, build).await? {
        Ok(())
    } else {
        Err(error)
    }
}

// Hold this row lock only while recording a checkpoint that authorizes
// new import work. Project deletion can then proceed during external waits.
async fn lock_import_project(conn: &mut PgConnection, build: Uuid) -> Result<bool, Error> {
    Ok(sqlx::query_scalar(
        "select p.deleting_at is null from image_builds b
         join image_releases r on r.id = b.release_id join projects p on p.id = r.project_id
         where b.id = $1 and b.test_result = 'pending' for share of p",
    )
    .bind(build)
    .fetch_optional(conn)
    .await?
    .unwrap_or(false))
}
