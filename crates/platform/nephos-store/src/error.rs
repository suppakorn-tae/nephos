//! Errors for the store: URL parsing, connection, and migrations.

use thiserror::Error;

/// A database error: an invalid URL, a failed connection or query, or a
/// migration that would not apply.
#[derive(Debug, Error)]
pub enum Error {
    /// The database URL or its connection options could not be parsed.
    #[error("invalid database URL or connection options: {0}")]
    Options(String),
    /// The requested operation conflicts with existing data.
    #[error("{0}")]
    Conflict(String),
    /// A setting value failed validation.
    #[error("{0}")]
    InvalidSetting(&'static str),
    /// A connection or query failed.
    #[error("database: {0}")]
    Sql(#[from] sqlx::Error),
    /// An embedded migration failed to apply.
    #[error("migrations: {0}")]
    Migrations(#[from] sqlx::migrate::MigrateError),
    /// The test-harness admin URL could not be parsed.
    #[error("invalid test admin URL: {0}")]
    AdminUrl(#[from] url::ParseError),
}

/// `Result` with the store error attached.
pub type Result<T> = std::result::Result<T, Error>;
