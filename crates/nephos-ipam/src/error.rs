//! Errors for allocation.

use thiserror::Error;

/// Why an allocation failed.
#[derive(Debug, Error)]
pub enum Error {
    /// The query failed.
    #[error("database: {0}")]
    Sql(#[from] sqlx::Error),
    /// Nothing is left to allocate.
    #[error("no free {0}")]
    Exhausted(&'static str),
    /// A referenced row does not exist.
    #[error("{0} not found")]
    NotFound(&'static str),
    /// The VPC range must be a /16 with its host bits zero (NET-02).
    #[error("invalid VPC range {0}: expected a /16 network such as 172.16.0.0/16")]
    InvalidRange(String),
    /// The VMID floor is below the ISO-01 minimum.
    #[error("VMID floor {0} is below the minimum of 10000")]
    InvalidVmidMin(i32),
    /// Lost the race too many times in a row.
    #[error("gave up allocating {0} after repeated conflicts")]
    Contended(&'static str),
}

/// `Result` with the allocation error attached.
pub type Result<T> = std::result::Result<T, Error>;
