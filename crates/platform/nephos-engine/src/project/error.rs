//! Errors of the project lifecycle module.

use thiserror::Error;

/// A project lifecycle error: a failed database query or job-queue operation.
#[derive(Debug, Error)]
pub enum Error {
    /// A database query failed.
    #[error("database: {0}")]
    Sql(#[from] sqlx::Error),
    /// A job-queue operation failed (e.g. enqueueing a reconcile job).
    #[error("queue: {0}")]
    Queue(#[from] crate::queue::Error),
}

/// `Result` with the project error attached.
pub type Result<T> = std::result::Result<T, Error>;
