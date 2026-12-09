//! Tailscale API client with OAuth client-credentials authentication.

mod client;
mod error;

pub use client::{DEFAULT_BASE_URL, TsClient};
pub use error::{Error, Result};
