//! The agent's connection to the panel: fetch the desired config, send the report.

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

/// Why a panel call failed. Either way the data plane is left as it is.
#[derive(Debug, Error)]
pub enum PanelError {
    /// The panel could not be reached (down, network, TLS).
    #[error("panel unreachable: {0}")]
    Unreachable(String),
    /// The panel answered with an error status.
    #[error("panel answered {status}: {body}")]
    Status {
        /// HTTP status code.
        status: u16,
        /// The body, for the log.
        body: String,
    },
}

/// What the cycle needs from the panel; a fake in tests, [`HttpPanel`] in production.
#[async_trait]
pub trait Panel: Send + Sync {
    /// The raw JSON body of this host's desired config.
    async fn fetch_config(&self) -> Result<Vec<u8>, PanelError>;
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
}

async fn check(response: reqwest::Response) -> Result<reqwest::Response, PanelError> {
    if response.status().is_success() {
        return Ok(response);
    }
    let status = response.status().as_u16();
    let body = response.text().await.unwrap_or_default();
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
        let bytes = response
            .bytes()
            .await
            .map_err(|e| PanelError::Unreachable(e.to_string()))?;
        Ok(bytes.to_vec())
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
