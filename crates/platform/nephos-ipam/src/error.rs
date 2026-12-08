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
    /// A requested subnet is not a /24 network (NET-10).
    #[error("invalid subnet {0}: expected a /24 network such as 172.16.4.0/24")]
    InvalidSubnet(String),
    /// A requested subnet is outside the VPC range (NET-10).
    #[error("subnet {0} is outside the VPC range {1}")]
    SubnetOutsideRange(String, String),
    /// A requested subnet is one of the reserved first four (NET-09).
    #[error("subnet octet {0} is reserved")]
    SubnetReserved(u8),
    /// A requested subnet is already allocated (NET-10).
    #[error("subnet {0} is already allocated")]
    SubnetTaken(String),
    /// The VMID floor is below the ISO-01 minimum.
    #[error("VMID floor {0} is below the minimum of 10000")]
    InvalidVmidMin(i32),
    /// The orphan-reaper grace period must not be negative.
    #[error("VMID reaper grace period {0} minutes is negative")]
    InvalidVmidGrace(i32),
    /// The VNI is already used by another subnet (NET-10).
    #[error("VNI {0} is already in use")]
    VniTaken(i32),
    /// The vnet_id is already used by another subnet (NET-10).
    #[error("vnet {0} is already in use")]
    VnetIdTaken(String),
    /// The short SDN zone is already used by another VPC (NET-08).
    #[error("SDN zone {0} is already in use")]
    ZoneTaken(String),
    /// Lost the race too many times in a row.
    #[error("gave up allocating {0} after repeated conflicts")]
    Contended(&'static str),
}

/// `Result` with the allocation error attached.
pub type Result<T> = std::result::Result<T, Error>;
