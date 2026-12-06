//! Errors of the job queue.

use thiserror::Error;

/// A queue error: a failed query, or an invalid job, worker or policy.
#[derive(Debug, Error)]
pub enum Error {
    /// A database query failed.
    #[error("database: {0}")]
    Sql(#[from] sqlx::Error),
    /// A job, worker id or channel was built with an empty value.
    #[error("{field} must not be empty")]
    EmptyField {
        /// The field that was empty.
        field: &'static str,
    },
    /// A `LISTEN` channel name is not a safe PostgreSQL identifier.
    #[error("invalid channel {0:?}: use 1-63 lowercase letters, digits or '_'")]
    Channel(String),
    /// A retry policy would never make progress.
    #[error("invalid retry policy: {0}")]
    RetryPolicy(&'static str),
}

/// `Result` with the queue error attached.
pub type Result<T> = std::result::Result<T, Error>;
