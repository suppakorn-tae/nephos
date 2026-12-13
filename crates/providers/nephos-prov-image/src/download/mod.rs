//! Image download (IMG-06, issue #38): fetch a build's disk image onto shared
//! storage with Proxmox `download-url`, verified against the source's
//! checksum. A mismatch is discarded and reported, never kept.
//!
//! The Proxmox side goes through [`ImageOps`], which [`PveImageOps`] backs with
//! the guarded `pve-client` (ARC-01) and the tests script. Every step is safe
//! to run twice (ARC-03): `download_url` and `delete_volume` return `None`
//! when there is nothing left to do.

#[cfg(test)]
pub(crate) mod tests;

use std::{path::Path, time::Duration};

use pve_client::{
    CloneRequest, DownloadUrlRequest, Error as PveError, GuardViolation, PveClient, StorageContent,
    Upid, VmCreate,
};
use sqlx::PgPool;
use uuid::Uuid;

pub use pve_client::{Checksum, ChecksumAlgorithm};

/// Why a download did not finish.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The database refused a query.
    #[error("database: {0}")]
    Sql(#[from] sqlx::Error),
    /// A Proxmox call failed or a guard refused it (ISO-01/02).
    #[error("proxmox: {0}")]
    Pve(#[from] PveError),
    /// A VMID allocation failed.
    #[error("allocation: {0}")]
    Ipam(#[from] nephos_ipam::Error),
    /// The build has no downloaded image yet.
    #[error("the build has no downloaded image yet")]
    NoImage,
    /// Template writes were deferred while the cluster was read-only.
    #[error("the cluster is read-only")]
    ReadOnly,
    /// A stored VMID is not a valid Nephos VMID.
    #[error("vmid {0} is not a Nephos VMID")]
    BadVmid(i32),
    /// The file did not match the source's checksum. It was discarded and the
    /// build is marked failed; the source needs a look.
    #[error("checksum mismatch for {volid}: expected {algorithm} {expected}; file discarded")]
    ChecksumMismatch {
        /// The volume the download would have created.
        volid: String,
        /// The algorithm of the expected digest.
        algorithm: &'static str,
        /// The expected digest.
        expected: String,
    },
}

/// The result type of the download and template flows.
pub type Result<T> = std::result::Result<T, Error>;

/// The result of one Proxmox call on [`ImageOps`].
pub type OpsResult<T> = std::result::Result<T, PveError>;

/// The Proxmox side of the image flows, as the guarded client offers it. The
/// mutating calls return `None` instead of a task when there is nothing to do.
#[async_trait::async_trait]
pub trait ImageOps: Send + Sync {
    /// Nodes currently online, for selecting a project import host.
    async fn online_nodes(&self) -> OpsResult<Vec<String>>;
    /// `download-url` onto shared storage; `None` when the volume is there.
    async fn download_url(&self, req: &DownloadUrlRequest) -> OpsResult<Option<Upid>>;
    /// Check for active writers and the reserved project volume.
    async fn project_image_transfer(
        &self,
        image: &pve_client::ProjectImage,
        directory: &Path,
    ) -> OpsResult<pve_client::ProjectImageTransfer>;
    /// Upload validated project image bytes.
    async fn upload_project_image(
        &self,
        image: &pve_client::ProjectImage,
        file: tokio::fs::File,
        timeout: Duration,
    ) -> OpsResult<Upid>;
    /// Delete a Nephos-written volume; `None` when it is already gone.
    async fn delete_volume(
        &self,
        node: &str,
        storage: &str,
        volid: &str,
    ) -> OpsResult<Option<Upid>>;
    /// Create a stopped VM whose disk is imported from `import_volid`, in the
    /// Nephos pool and carrying `spec.create_token`, but not yet tagged (a
    /// pool-scoped token cannot set tags at create); `None` when the VMID is
    /// already in the pool. Wait for the task, then call
    /// [`Self::finish_create`].
    async fn create_vm_from_import(&self, spec: &ImportVm) -> OpsResult<Option<Upid>>;
    /// Whether `vmid` is already a complete Nephos VM (in the pool, tagged, in
    /// range). A VM that exists untagged, or not at all, is `false`.
    async fn nephos_vm_exists(&self, vmid: u32) -> OpsResult<bool>;
    /// Add the Nephos tag to the VM [`Self::create_vm_from_import`] made, or
    /// finish an interrupted create; refused unless the VM is provably ours.
    /// Only call it while the database says the create is open for `token`.
    async fn finish_create(&self, vmid: u32, token: Uuid) -> OpsResult<()>;
    /// Turn a stopped Nephos VM into a template; `None` when it already is.
    async fn make_template(&self, vmid: u32) -> OpsResult<Option<Upid>>;
    /// Full-clone a template; `None` when the new VMID exists.
    async fn clone_vm(&self, req: &CloneRequest) -> OpsResult<Option<Upid>>;
    /// Delete a VM; `None` when it is already gone.
    async fn delete_vm(&self, vmid: u32) -> OpsResult<Option<Upid>>;
    /// Wait for a task to leave `running`.
    async fn wait_task(&self, upid: &Upid, timeout: Duration) -> OpsResult<()>;
}

/// A VM to create from an imported disk image (the template of a build).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportVm {
    /// The VMID, allocated by the database before the call (ARC-03).
    pub vmid: u32,
    /// The VM name.
    pub name: String,
    /// The Proxmox node that creates it.
    pub node: String,
    /// The storage the disk is imported onto (shared storage, IMG-11).
    pub storage: String,
    /// The `import` volume the disk comes from.
    pub import_volid: String,
    /// The token the database recorded for this create; it goes into the VM
    /// description and is what proves the VM is ours afterwards.
    pub create_token: Uuid,
}

/// The real [`ImageOps`] over the guarded `pve-client` (ARC-01).
#[derive(Debug, Clone)]
pub struct PveImageOps {
    client: PveClient,
}

impl PveImageOps {
    /// Wrap a client. Nothing is sent yet.
    pub fn new(client: PveClient) -> Self {
        Self { client }
    }
}

#[async_trait::async_trait]
impl ImageOps for PveImageOps {
    async fn online_nodes(&self) -> OpsResult<Vec<String>> {
        Ok(self
            .client
            .nodes()
            .await?
            .into_iter()
            .filter(|node| node.status == "online")
            .map(|node| node.node)
            .collect())
    }

    async fn download_url(&self, req: &DownloadUrlRequest) -> OpsResult<Option<Upid>> {
        self.client.download_url(req).await
    }

    async fn project_image_transfer(
        &self,
        image: &pve_client::ProjectImage,
        directory: &Path,
    ) -> OpsResult<pve_client::ProjectImageTransfer> {
        self.client.project_image_transfer(image, directory).await
    }

    async fn upload_project_image(
        &self,
        image: &pve_client::ProjectImage,
        file: tokio::fs::File,
        timeout: Duration,
    ) -> OpsResult<Upid> {
        self.client
            .upload_project_image(image, file.into(), timeout)
            .await
    }

    async fn delete_volume(
        &self,
        node: &str,
        storage: &str,
        volid: &str,
    ) -> OpsResult<Option<Upid>> {
        self.client.delete_volume(node, storage, volid).await
    }

    async fn create_vm_from_import(&self, spec: &ImportVm) -> OpsResult<Option<Upid>> {
        let import_volid = if spec.import_volid.ends_with(".ova") {
            self.client.ova_disk(&spec.node, &spec.import_volid).await?
        } else {
            spec.import_volid.clone()
        };
        let req = VmCreate::new(
            &spec.node,
            spec.vmid,
            &spec.name,
            &spec.storage,
            import_volid,
            spec.create_token.to_string(),
        );
        self.client.create_vm(&req).await
    }

    async fn nephos_vm_exists(&self, vmid: u32) -> OpsResult<bool> {
        match self.client.find_vm(vmid).await {
            Ok(vm) => Ok(vm.is_some()),
            // in the pool without the tag: an open create, not a complete VM
            Err(PveError::Guard(GuardViolation::MissingTag { .. })) => Ok(false),
            Err(e) => Err(e),
        }
    }

    async fn finish_create(&self, vmid: u32, token: Uuid) -> OpsResult<()> {
        self.client
            .finish_untagged_create(vmid, &token.to_string())
            .await
            .map(|_| ())
    }

    async fn make_template(&self, vmid: u32) -> OpsResult<Option<Upid>> {
        self.client.make_template(vmid).await
    }

    async fn clone_vm(&self, req: &CloneRequest) -> OpsResult<Option<Upid>> {
        self.client.clone_vm(req).await
    }

    async fn delete_vm(&self, vmid: u32) -> OpsResult<Option<Upid>> {
        self.client.delete_vm(vmid).await
    }

    async fn wait_task(&self, upid: &Upid, timeout: Duration) -> OpsResult<()> {
        self.client.wait_task(upid, timeout).await
    }
}

/// One download: where it comes from, what it must hash to, where it lands.
#[derive(Debug, Clone)]
pub struct DownloadRequest {
    /// The build the file belongs to.
    pub build_id: Uuid,
    /// The Proxmox node that fetches it.
    pub node: String,
    /// Shared storage, e.g. `backup-nfs` (needs `import` content).
    pub storage: String,
    /// The source URL.
    pub url: String,
    /// The target file name (carries a `.qcow2`/`.raw`/... extension).
    pub filename: String,
    /// The checksum the source publishes.
    pub checksum: Checksum,
    /// How long the download task may run.
    pub timeout: Duration,
}

/// Downloads a build's image and verifies it.
///
/// Checks and fixes up in order: `download-url` (skipped when the volume is
/// already there), wait, then record the volume and checksum on the build.
/// On a checksum mismatch the volume is deleted, the build is marked failed
/// and removed (so it is never offered), and [`Error::ChecksumMismatch`] is
/// returned. Returns the volume ID.
pub async fn download_build(
    pool: &PgPool,
    ops: &dyn ImageOps,
    req: &DownloadRequest,
) -> Result<String> {
    let download = DownloadUrlRequest::new(
        &req.node,
        &req.storage,
        &req.url,
        StorageContent::Import,
        &req.filename,
        req.checksum.clone(),
    );
    let volid = download.volume_id();
    if let Some(upid) = ops.download_url(&download).await? {
        match ops.wait_task(&upid, req.timeout).await {
            Ok(()) => {}
            Err(PveError::TaskFailed { exit_status, .. })
                if exit_status.to_ascii_lowercase().contains("checksum") =>
            {
                discard(pool, ops, req, &volid).await?;
                return Err(Error::ChecksumMismatch {
                    volid,
                    algorithm: req.checksum.algorithm().as_str(),
                    expected: req.checksum.hex().to_owned(),
                });
            }
            Err(e) => return Err(e.into()),
        }
    }
    record_download(pool, req.build_id, &volid, &req.checksum).await?;
    Ok(volid)
}

pub(crate) async fn record_download(
    pool: &PgPool,
    build: Uuid,
    volid: &str,
    checksum: &Checksum,
) -> Result<()> {
    sqlx::query(
        "update image_builds set nas_volid = $2, checksum = $3 \
         where id = $1 and removed_at is null",
    )
    .bind(build)
    .bind(volid)
    .bind(format!(
        "{}:{}",
        checksum.algorithm().as_str(),
        checksum.hex()
    ))
    .execute(pool)
    .await?;
    Ok(())
}

/// Throws a bad download away: the volume goes (Proxmox usually already did
/// it; deleting twice is a no-op) and the build is marked failed and removed.
async fn discard(
    pool: &PgPool,
    ops: &dyn ImageOps,
    req: &DownloadRequest,
    volid: &str,
) -> Result<()> {
    tracing::warn!(build_id = %req.build_id, volume = volid, "checksum mismatch; discarding download");
    if let Some(upid) = ops.delete_volume(&req.node, &req.storage, volid).await? {
        ops.wait_task(&upid, req.timeout).await?;
    }
    sqlx::query(
        "update image_builds set test_result = 'failed', nas_volid = null, \
                removed_at = coalesce(removed_at, now()) \
         where id = $1",
    )
    .bind(req.build_id)
    .execute(pool)
    .await?;
    Ok(())
}
