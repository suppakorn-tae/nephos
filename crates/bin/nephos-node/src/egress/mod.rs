//! Egress: the host rules and routes that carry VPC traffic out (NET-04, NET-13).

pub mod nft;
pub mod plane;
pub mod routes;

#[cfg(test)]
mod tests;
