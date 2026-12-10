//! Creation and revocation of one-time Tailscale auth keys.

use std::fmt;

use reqwest::{Method, StatusCode};
use serde::Deserialize;
use serde_json::json;
use time::{OffsetDateTime, UtcOffset};
use url::Url;

use crate::client::{require_success, transport_error};
use crate::{Error, Result, TsClient};

/// A one-time auth key returned by Tailscale at creation.
#[derive(Deserialize)]
pub struct AuthKey {
    pub id: String,
    pub key: String,
    #[serde(with = "time::serde::rfc3339")]
    pub expires: OffsetDateTime,
}

impl fmt::Debug for AuthKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuthKey")
            .field("id", &self.id)
            .field("key", &"[redacted]")
            .field("expires", &self.expires)
            .finish()
    }
}

impl TsClient {
    /// Create a preauthorized one-time key with the given tag and a one-hour lifetime.
    pub async fn create_auth_key(&self, tag: &str) -> Result<AuthKey> {
        let url = self.keys_endpoint(&[])?;
        let body = json!({
            "capabilities": {
                "devices": {
                    "create": {
                        "reusable": false,
                        "ephemeral": false,
                        "preauthorized": true,
                        "tags": [tag],
                    },
                },
            },
            "expirySeconds": 3600,
            "description": "nephos",
        });
        let response = self
            .authenticated_request(Method::POST, url, Some(&body))
            .await?;
        require_success(response.status())?;
        let mut key: AuthKey = response.json().await.map_err(|error| {
            if error.is_decode() {
                Error::Decode("invalid auth key response".into())
            } else {
                transport_error(&error)
            }
        })?;
        key.expires = key
            .expires
            .checked_to_offset(UtcOffset::UTC)
            .ok_or_else(|| Error::Decode("invalid auth key expiry".into()))?;
        Ok(key)
    }

    /// Revoke an auth key. A key that is already gone counts as success.
    pub async fn delete_auth_key(&self, id: &str) -> Result<()> {
        if matches!(id, "" | "." | "..") {
            return Err(Error::Config("invalid auth key ID".into()));
        }
        let url = self.keys_endpoint(&[id])?;
        let response = self
            .authenticated_request(Method::DELETE, url, None)
            .await?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(());
        }
        require_success(response.status())
    }

    fn keys_endpoint(&self, suffix: &[&str]) -> Result<Url> {
        // Reuse the configured tailnet path and replace its final `devices` segment.
        let mut url = self.devices_endpoint()?;
        url.path_segments_mut()
            .map_err(|_| Error::Config("invalid API base path".into()))?
            .pop()
            .push("keys")
            .extend(suffix);
        Ok(url)
    }
}
