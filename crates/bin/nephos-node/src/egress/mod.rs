//! Egress: the host rules and routes that carry VPC traffic out (NET-04, NET-13).

pub(crate) mod hairpin;
pub mod nft;
pub(crate) mod pairs;
pub mod plane;
pub mod routes;

pub(crate) use pairs::PairError;

#[cfg(test)]
mod tests;
