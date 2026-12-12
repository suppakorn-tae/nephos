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

#[derive(Deserialize)]
struct KeyList {
    keys: Vec<KeyId>,
}

#[derive(Deserialize)]
struct KeyId {
    id: String,
}

#[derive(Deserialize)]
struct KeyMetadata {
    description: Option<String>,
}

impl TsClient {
    /// Create a preauthorized one-time key with the given tag and a one-hour lifetime.
    pub async fn create_auth_key(&self, tag: &str) -> Result<AuthKey> {
        self.create_auth_key_with_description(tag, "nephos").await
    }

    /// Create a one-time key with a description suitable for matching on recovery.
    pub async fn create_auth_key_with_description(
        &self,
        tag: &str,
        description: &str,
    ) -> Result<AuthKey> {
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
            "description": description,
        });
        let response = self
            .authenticated_request_once(Method::POST, url, Some(&body))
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

    /// Find the ID of a key with an exact description. Listing and reading
    /// metadata never return the original credential.
    pub async fn find_auth_key_by_description(&self, description: &str) -> Result<Option<String>> {
        let url = self.keys_endpoint(&[])?;
        let response = self.authenticated_request(Method::GET, url, None).await?;
        require_success(response.status())?;
        let listed: KeyList = response.json().await.map_err(key_metadata_error)?;
        let mut matched = None;
        for KeyId { id } in listed.keys {
            validate_key_id(&id)?;
            let url = self.keys_endpoint(&[&id])?;
            let response = self.authenticated_request(Method::GET, url, None).await?;
            if response.status() == StatusCode::NOT_FOUND {
                continue;
            }
            require_success(response.status())?;
            let key: KeyMetadata = response.json().await.map_err(key_metadata_error)?;
            if key.description.as_deref() == Some(description) && matched.replace(id).is_some() {
                return Err(Error::Decode("ambiguous auth key description".into()));
            }
        }
        Ok(matched)
    }

    /// Revoke an auth key. A key that is already gone counts as success.
    pub async fn delete_auth_key(&self, id: &str) -> Result<()> {
        validate_key_id(id)?;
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

fn validate_key_id(id: &str) -> Result<()> {
    if matches!(id, "" | "." | "..") {
        return Err(Error::Config("invalid auth key ID".into()));
    }
    Ok(())
}

fn key_metadata_error(error: reqwest::Error) -> Error {
    if error.is_decode() {
        Error::Decode("invalid auth key metadata response".into())
    } else {
        transport_error(&error)
    }
}
