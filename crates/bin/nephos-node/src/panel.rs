//! The agent's connection to the panel for configs, reports and release downloads.

use std::time::Duration;

use async_trait::async_trait;
use nephos_proto::AgentReport;
use thiserror::Error;

/// Path of `GET` desired config on the panel (must match `nephos-api`'s `agents` module).
pub const CONFIG_PATH: &str = "/api/agent/v1/config";
/// Path of `POST` report on the panel.
pub const REPORT_PATH: &str = "/api/agent/v1/report";
/// Path of `POST` enrolment on the panel.
pub const ENROL_PATH: &str = "/api/agent/v1/enrol";
/// Maximum number of config bytes the agent accepts from the panel.
pub const MAX_CONFIG_BYTES: usize = 4 * 1024 * 1024;
// The panel's verified release endpoint serves binaries up to this size.
const MAX_RELEASE_BYTES: usize = 128 * 1024 * 1024;
const MAX_ERROR_BYTES: usize = 4 * 1024;

/// Why a panel call failed. Either way the data plane is left as it is.
#[derive(Debug, Error)]
pub enum PanelError {
    /// The panel could not be reached (down, network, TLS).
    #[error("panel unreachable: {0}")]
    Unreachable(String),
    /// The panel response exceeded its size limit.
    #[error("panel response is larger than {limit} bytes")]
    TooLarge {
        /// Maximum accepted size in bytes.
        limit: usize,
    },
    /// The panel answered with an error status.
    #[error("panel answered {status}: {body}")]
    Status {
        /// HTTP status code.
        status: u16,
        /// The body, for the log.
        body: String,
    },
    /// The release response did not confirm the digest from the config.
    #[error("release response X-Agent-SHA256 is missing or differs from the config")]
    ReleaseDigest,
}

/// What the cycle needs from the panel; a fake in tests, [`HttpPanel`] in production.
#[async_trait]
pub trait Panel: Send + Sync {
    /// The raw JSON body of this host's desired config.
    async fn fetch_config(&self) -> Result<Vec<u8>, PanelError>;
    /// Downloads a release whose response digest matches the config.
    async fn fetch_release(
        &self,
        version: &semver::Version,
        sha256: &str,
    ) -> Result<Vec<u8>, PanelError>;
    /// Sends one report.
    async fn send_report(&self, report: &AgentReport) -> Result<(), PanelError>;
}

/// The mutual-TLS HTTPS client.
pub struct HttpPanel {
    client: reqwest::Client,
    base: String,
}

impl HttpPanel {
    /// Builds the client from the enrolled identity and the panel CA bundle.
    pub fn new(base_url: &str, identity_pem: &[u8], ca_pem: &[u8]) -> Result<Self, reqwest::Error> {
        let client = reqwest::Client::builder()
            .https_only(true)
            .redirect(reqwest::redirect::Policy::none())
            // Trust only the enrolled panel CA, never the system roots.
            .tls_certs_only(reqwest::Certificate::from_pem_bundle(ca_pem)?)
            .identity(reqwest::Identity::from_pem(identity_pem)?)
            .timeout(Duration::from_secs(30))
            .build()?;
        Ok(Self {
            client,
            base: base_url.trim_end_matches('/').to_owned(),
        })
    }

    #[cfg(test)]
    pub(crate) fn plain(base: &str) -> Self {
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        Self {
            client,
            base: base.to_owned(),
        }
    }
}

enum Overflow {
    Reject,
    Truncate,
}

async fn read_body(
    mut response: reqwest::Response,
    limit: usize,
    overflow: Overflow,
) -> Result<Vec<u8>, PanelError> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| PanelError::Unreachable(e.to_string()))?
    {
        let remaining = limit - bytes.len();
        if chunk.len() > remaining && matches!(overflow, Overflow::Reject) {
            return Err(PanelError::TooLarge { limit });
        }
        bytes.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
        if bytes.len() == limit && matches!(overflow, Overflow::Truncate) {
            break;
        }
    }
    Ok(bytes)
}

async fn read_capped(response: reqwest::Response, limit: usize) -> Result<Vec<u8>, PanelError> {
    if response.content_length().is_some_and(|n| n > limit as u64) {
        return Err(PanelError::TooLarge { limit });
    }
    read_body(response, limit, Overflow::Reject).await
}

async fn check(response: reqwest::Response) -> Result<reqwest::Response, PanelError> {
    if response.status().is_success() {
        return Ok(response);
    }
    let status = response.status().as_u16();
    let bytes = read_body(response, MAX_ERROR_BYTES, Overflow::Truncate)
        .await
        .unwrap_or_default();
    let mut body = String::from_utf8_lossy(&bytes).into_owned();
    // Lossy replacement characters can take more bytes than the original sequence.
    body.truncate(body.floor_char_boundary(MAX_ERROR_BYTES));
    Err(PanelError::Status { status, body })
}

#[async_trait]
impl Panel for HttpPanel {
    async fn fetch_config(&self) -> Result<Vec<u8>, PanelError> {
        let url = format!("{}{CONFIG_PATH}", self.base);
        let response = self
            .client
            .get(url)
            .send()
            .await
            .map_err(|e| PanelError::Unreachable(e.to_string()))?;
        let response = check(response).await?;
        read_capped(response, MAX_CONFIG_BYTES).await
    }

    async fn fetch_release(
        &self,
        version: &semver::Version,
        sha256: &str,
    ) -> Result<Vec<u8>, PanelError> {
        let url = format!("{}/api/agent/v1/releases/{version}", self.base);
        let response = self
            .client
            .get(url)
            .send()
            .await
            .map_err(|e| PanelError::Unreachable(e.to_string()))?;
        let response = check(response).await?;
        if response
            .headers()
            .get("x-agent-sha256")
            .and_then(|v| v.to_str().ok())
            != Some(sha256)
        {
            return Err(PanelError::ReleaseDigest);
        }
        read_capped(response, MAX_RELEASE_BYTES).await
    }

    async fn send_report(&self, report: &AgentReport) -> Result<(), PanelError> {
        let url = format!("{}{REPORT_PATH}", self.base);
        let response = self
            .client
            .post(url)
            .json(report)
            .send()
            .await
            .map_err(|e| PanelError::Unreachable(e.to_string()))?;
        check(response).await.map(|_| ())
    }
}

#[cfg(test)]
#[path = "panel_tests.rs"]
mod tests;
