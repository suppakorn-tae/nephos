//! Credential-safe errors from the Tailscale client.

/// A Tailscale request or configuration error.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The HTTP exchange failed.
    #[error("Tailscale transport error: {0}")]
    Transport(String),
    /// Tailscale returned an unsuccessful HTTP status.
    #[error("Tailscale API error ({status}): {message}")]
    Api { status: u16, message: String },
    /// The token response was invalid.
    #[error("Tailscale response could not be decoded: {0}")]
    Decode(String),
    /// The client configuration was invalid.
    #[error("invalid Tailscale client configuration: {0}")]
    Config(String),
}

/// A result from the Tailscale client.
pub type Result<T> = std::result::Result<T, Error>;
