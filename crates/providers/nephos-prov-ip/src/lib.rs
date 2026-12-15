//! Provider for kind ip: pure builders for the 1:1 NAT sections of a host config.
//!
//! The delivery loader (`nephos-api` agents `nat.rs`) reads the rows; this
//! crate owns the policy — which attached address is probed, published as a
//! 1:1 NAT pair and held as a keepalived VIP — with no SQL of its own.

mod build;
mod rows;

pub use build::{PROBE_INTERVAL_SECONDS, instances, pairs, pool_interface, probes};
pub use rows::{AddressRow, Error, PoolRow};

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
