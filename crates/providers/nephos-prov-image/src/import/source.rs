//! URL admission and streamed validation for project image sources.

use std::{io, time::Duration};

use futures::TryStreamExt;

use reqwest::{Client, Url, header, redirect};
use sha2::{Digest, Sha256};
use tokio_util::io::StreamReader;

use crate::download::{Checksum, ChecksumAlgorithm};

use super::{Error, TASK_TIMEOUT, format};

/// A validated import source and its required SHA-256 digest.
pub struct Source {
    pub(super) url: Url,
    pub(super) checksum: Checksum,
    extension: &'static str,
}

impl Source {
    /// Accepts direct image links on the deployment's trusted HTTPS origin.
    pub fn parse(url: &str, sha256: &str, origin: &Url) -> Result<Self, &'static str> {
        let url = (url.len() <= 2048)
            .then(|| Url::parse(url).ok())
            .flatten()
            .filter(|url| {
                url.scheme() == "https"
                    && url.origin() == origin.origin()
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.query().is_none()
                    && url.fragment().is_none()
            })
            .ok_or("use a direct HTTPS URL on the configured image import origin")?;
        let extension = match url.path().rsplit_once('.').map(|(_, ext)| ext) {
            Some(ext) if ext.eq_ignore_ascii_case("qcow2") => "qcow2",
            Some(ext) if ext.eq_ignore_ascii_case("raw") || ext.eq_ignore_ascii_case("img") => {
                "raw"
            }
            Some(ext) if ext.eq_ignore_ascii_case("ova") => "ova",
            _ => return Err("image URL must end in .qcow2, .raw, .img or .ova"),
        };
        let checksum = Checksum::new(ChecksumAlgorithm::Sha256, sha256)
            .map_err(|_| "sha256 must contain 64 hexadecimal digits")?;
        Ok(Self {
            url,
            checksum,
            extension,
        })
    }

    /// The canonical URL persisted for the worker.
    pub fn url(&self) -> &str {
        self.url.as_str()
    }

    /// The digest in the same representation as a downloaded build.
    pub fn stored_checksum(&self) -> String {
        format!("sha256:{}", self.checksum.hex())
    }

    pub(super) fn filename(&self, build_id: uuid::Uuid) -> String {
        format!("nephos-{build_id}.{}", self.extension)
    }

    pub(super) async fn validate(&self) -> Result<(), Error> {
        let client = Client::builder()
            .redirect(redirect::Policy::none())
            .connect_timeout(Duration::from_secs(15))
            .read_timeout(Duration::from_secs(15))
            .timeout(TASK_TIMEOUT)
            .build()?;
        let response = client
            .get(self.url.clone())
            .header(header::ACCEPT_ENCODING, "identity")
            .send()
            .await?;
        if response.status() != reqwest::StatusCode::OK
            || response.headers().contains_key(header::CONTENT_RANGE)
            || response.headers().contains_key(header::CONTENT_ENCODING)
        {
            return Err(Error::InvalidSource);
        }

        // Bind validation to the exact bytes Proxmox will accept on its own download.
        let mut digest = Sha256::new();
        let stream = response.bytes_stream().map_ok(|chunk| {
            digest.update(&chunk);
            chunk
        });
        let reader = StreamReader::new(stream.map_err(io::Error::other));
        format::validate(self.extension, reader).await?;
        if hex::encode(digest.finalize()) != self.checksum.hex() {
            return Err(Error::InvalidSource);
        }
        Ok(())
    }
}

/// Returns the operator-configured origin, or disables URL imports if unset or invalid.
pub fn configured_origin() -> Option<Url> {
    Url::parse(&std::env::var("NEPHOS_IMAGE_IMPORT_ORIGIN").ok()?)
        .ok()
        .filter(|url| {
            url.scheme() == "https"
                && url.host().is_some()
                && url.username().is_empty()
                && url.password().is_none()
                && url.path() == "/"
                && url.query().is_none()
                && url.fragment().is_none()
        })
}
