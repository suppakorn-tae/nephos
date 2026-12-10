//! Tailscale API client with OAuth client-credentials authentication.

mod client;
mod devices;
mod error;

pub use client::{DEFAULT_BASE_URL, TsClient};
pub use devices::Device;
pub use error::{Error, Result};
