//! Errors of the reconcile loop.

use thiserror::Error;

/// A reconcile error: a failed query, a missing provider or resource, or a
/// provider that never reaches the spec.
#[derive(Debug, Error)]
pub enum Error {
    /// A database query failed.
    #[error("database: {0}")]
    Sql(#[from] sqlx::Error),
    /// A queue operation failed.
    #[error("queue: {0}")]
    Queue(#[from] crate::queue::Error),
    /// A project image import step failed.
    #[error("project image import: {0}")]
    ImageImport(#[from] nephos_prov_image::import::Error),
    /// Reclaiming a deleted project's backup archive failed.
    #[error("project backup reclaim: {0}")]
    BackupReclaim(#[from] crate::backup_reclaim::ReclaimError),
    /// A project finalize step failed.
    #[error("project: {0}")]
    Project(#[from] crate::project::Error),
    /// An add-on install on a running VM failed.
    #[error("add-on install: {0}")]
    AddonInstall(#[from] nephos_prov_addon::agent_install::Error),
    /// No provider is registered for the resource's kind.
    #[error("no provider registered for kind {0:?}")]
    ProviderNotRegistered(String),
    /// A resource row does not exist.
    #[error("resource {0} not found")]
    ResourceNotFound(String),
    /// The provider did not reach the spec within the step budget.
    #[error("reconcile did not terminate within {0} steps")]
    TooManySteps(usize),
    /// The job's lease was lost while it ran (reaped and maybe handed to
    /// another worker, or renewals kept failing). The run was stopped and the
    /// job is not settled by this worker.
    #[error("lease on job {0} lost while it ran")]
    LeaseLost(uuid::Uuid),
}

/// `Result` with the reconcile error attached.
pub type Result<T> = std::result::Result<T, Error>;
