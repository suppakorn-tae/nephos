//! Errors returned by Cloudflare requests and their response decoders.

/// A Cloudflare request or client configuration failure.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The HTTP exchange failed before a complete response was received.
    #[error("Cloudflare transport: {0}")]
    Transport(String),
    /// Cloudflare rejected the request. Code is zero when no API code is available.
    #[error("Cloudflare API (HTTP {status}, code {code}): {message}")]
    Api {
        status: u16,
        code: i64,
        message: String,
    },
    /// A successful response did not have the expected shape.
    #[error("Cloudflare response: {0}")]
    Decode(String),
    /// The client settings could not be used.
    #[error("Cloudflare configuration: {0}")]
    Config(String),
}

/// A result from this client.
pub type Result<T> = std::result::Result<T, Error>;
