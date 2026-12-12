//! Tunnel credentials carried only in the agent configuration.

use serde::{Deserialize, Serialize};
use std::fmt;

/// Per-VPC tunnel configuration.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TunnelConfig {
    /// Credential used by the gateway to connect.
    pub token: TunnelToken,
}

/// A wire-serializable token whose formatting is always redacted.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct TunnelToken(String);

impl TunnelToken {
    /// Wrap a token for transmission.
    pub fn new(token: String) -> Self {
        Self(token)
    }
    /// Explicitly expose the token for use by the gateway.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for TunnelToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[redacted]")
    }
}

impl fmt::Display for TunnelToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[redacted]")
    }
}
