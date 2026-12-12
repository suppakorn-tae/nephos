//! Tailscale device discovery, removal, and subnet route approval.

use reqwest::{Method, StatusCode};
use serde::Deserialize;
use serde_json::json;

use crate::client::{require_success, transport_error};
use crate::{Error, Result, TsClient};

/// Device details used to identify and manage a node on the tailnet.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Device {
    /// Stable node ID returned as `nodeId` by Tailscale.
    #[serde(rename = "nodeId")]
    pub id: String,
    pub hostname: String,
    pub addresses: Vec<String>,
    #[serde(default)]
    pub tags: Vec<String>,
}

#[derive(Deserialize)]
struct DevicesResponse {
    devices: Vec<Device>,
}

impl TsClient {
    /// List the devices on the configured tailnet.
    pub async fn list_devices(&self) -> Result<Vec<Device>> {
        let mut url = self.devices_endpoint()?;
        url.query_pairs_mut().append_pair("fields", "all");
        let response = self.authenticated_request(Method::GET, url, None).await?;
        require_success(response.status())?;
        let body: DevicesResponse = response.json().await.map_err(|error| {
            if error.is_decode() {
                Error::Decode("invalid device list response".into())
            } else {
                transport_error(&error)
            }
        })?;
        Ok(body.devices)
    }

    /// Find the first device with an exact hostname match.
    pub async fn find_device_by_hostname(&self, hostname: &str) -> Result<Option<Device>> {
        Ok(self
            .list_devices()
            .await?
            .into_iter()
            .find(|device| device.hostname == hostname))
    }

    /// Delete a device. A device that is already gone counts as success.
    pub async fn delete_device(&self, id: &str) -> Result<()> {
        validate_device_id(id)?;
        let url = self.endpoint(&["device", id])?;
        let response = self
            .authenticated_request(Method::DELETE, url, None)
            .await?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(());
        }
        require_success(response.status())
    }

    /// Replace the device's enabled subnet routes with exactly this list.
    pub async fn set_routes(&self, id: &str, routes: &[String]) -> Result<()> {
        validate_device_id(id)?;
        let url = self.endpoint(&["device", id, "routes"])?;
        let body = json!({"routes": routes});
        let response = self
            .authenticated_request(Method::POST, url, Some(&body))
            .await?;
        require_success(response.status())
    }
}

fn validate_device_id(id: &str) -> Result<()> {
    if matches!(id, "" | "." | "..") {
        return Err(Error::Config("invalid device ID".into()));
    }
    Ok(())
}
