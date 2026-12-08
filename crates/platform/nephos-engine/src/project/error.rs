//! Errors of the project lifecycle module.

use thiserror::Error;

/// A project lifecycle error: a failed database query.
#[derive(Debug, Error)]
pub enum Error {
    /// A database query failed.
    #[error("database: {0}")]
    Sql(#[from] sqlx::Error),
}

/// `Result` with the project error attached.
pub type Result<T> = std::result::Result<T, Error>;
