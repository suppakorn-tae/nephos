//! Cloudflare API client: tunnels (remote-managed), DNS records.

mod client;
mod dns;
mod error;
mod tunnels;
mod zones;

pub use client::{CfClient, DEFAULT_BASE_URL};
pub use dns::DnsRecord;
pub use error::{Error, Result};
pub use tunnels::{Ingress, Tunnel};
pub use zones::Zone;
