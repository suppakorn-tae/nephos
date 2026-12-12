//! Fetch bounded release metadata and assets from GitHub.

use reqwest::{Client, Response, StatusCode};
use serde::Deserialize;
use time::OffsetDateTime;

use super::Error;

pub(super) const AGENT: &str = "nephos-node-x86_64-linux";
pub(super) const CHECKSUM: &str = "nephos-node-x86_64-linux.sha256";
pub(super) const SIGNATURE: &str = "nephos-node-x86_64-linux.minisig";
const MAX_SIDECAR: usize = 16 * 1024;

pub(super) struct Feed<'a> {
    pub client: &'a Client,
    pub latest_url: &'a str,
    pub download_base: &'a str,
}

#[derive(Deserialize)]
pub(super) struct Entry {
    pub tag_name: String,
    pub body: Option<String>,
    #[serde(with = "time::serde::rfc3339")]
    pub published_at: OffsetDateTime,
    draft: bool,
    prerelease: bool,
    #[serde(default)]
    assets: Vec<Asset>,
}

impl Entry {
    pub fn require_agent_assets(&self) -> Result<(), Error> {
        for name in [AGENT, CHECKSUM, SIGNATURE] {
            if !self
                .assets
                .iter()
                .any(|a| a.name == name && a.state == "uploaded")
            {
                return Err(Error::InvalidRelease(
                    "missing a required uploaded agent asset",
                ));
            }
        }
        Ok(())
    }
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    state: String,
}

pub(super) struct Files {
    pub agent: Vec<u8>,
    pub checksum: Vec<u8>,
    pub signature: Vec<u8>,
}

impl Feed<'_> {
    pub async fn latest(&self) -> Result<Option<Entry>, Error> {
        let response = self.client.get(self.latest_url).send().await?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let entry: Entry = serde_json::from_slice(&bounded(response, 2 * 1024 * 1024).await?)?;
        if entry.draft || entry.prerelease {
            return Err(Error::InvalidRelease("expected a published stable release"));
        }
        Ok(Some(entry))
    }

    pub async fn download(&self, entry: &Entry) -> Result<Files, Error> {
        Ok(Files {
            checksum: self.asset(&entry.tag_name, CHECKSUM, MAX_SIDECAR).await?,
            signature: self.asset(&entry.tag_name, SIGNATURE, MAX_SIDECAR).await?,
            agent: self
                .asset(&entry.tag_name, AGENT, 128 * 1024 * 1024)
                .await?,
        })
    }

    async fn asset(&self, tag: &str, name: &str, limit: usize) -> Result<Vec<u8>, Error> {
        let url = format!("{}/{tag}/{name}", self.download_base);
        bounded(self.client.get(url).send().await?, limit).await
    }
}

async fn bounded(response: Response, limit: usize) -> Result<Vec<u8>, Error> {
    let mut response = response.error_for_status()?;
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if bytes.len() + chunk.len() > limit {
            return Err(Error::InvalidRelease("response exceeds size limit"));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}
