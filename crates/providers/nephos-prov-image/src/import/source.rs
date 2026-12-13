//! URL admission and streamed validation for project image sources.

use std::time::Duration;

use futures::TryStreamExt;

use reqwest::{Client, Url, header, redirect};
use sha2::{Digest, Sha256};
use tokio::fs::File;
use tokio::io::{AsyncSeekExt, AsyncWriteExt, BufReader};

use crate::download::{Checksum, ChecksumAlgorithm};

use super::{Error, TASK_TIMEOUT, format};

const MAX_SOURCE_BYTES: u64 = 32 * 1024 * 1024 * 1024;
const TEMP_SPACE_RESERVE: u64 = 512 * 1024 * 1024;

/// A validated import source and its required SHA-256 digest.
pub struct Source {
    pub(super) url: Url,
    pub(super) checksum: Checksum,
    extension: &'static str,
    pub(super) max_bytes: u64,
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
            max_bytes: MAX_SOURCE_BYTES,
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

    pub(super) async fn stage(&self) -> Result<(File, u64), Error> {
        let client = Client::builder()
            .redirect(redirect::Policy::none())
            .no_proxy()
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
            || response
                .content_length()
                .is_some_and(|size| size > self.max_bytes)
        {
            return Err(Error::InvalidSource);
        }

        // Stage anonymously so cancellation drops the file and clients can
        // only upload the exact bytes checked here.
        let mut file = File::from_std(tempfile::tempfile()?);
        let size = self.stage_body(response, &mut file).await?;
        file.rewind().await?;
        format::validate(self.extension, BufReader::new(&mut file)).await?;
        file.rewind().await?;
        Ok((file, size))
    }

    pub(super) async fn stage_body(
        &self,
        response: reqwest::Response,
        file: &mut File,
    ) -> Result<u64, Error> {
        let mut digest = Sha256::new();
        let mut stream = response.bytes_stream();
        let mut size = 0;
        while let Some(chunk) = stream.try_next().await? {
            let bytes = chunk.len() as u64;
            size += bytes;
            if size > self.max_bytes {
                return Err(Error::InvalidSource);
            }
            let space = rustix::fs::fstatvfs(&*file).map_err(std::io::Error::from)?;
            if bytes
                > space
                    .f_bavail
                    .saturating_mul(space.f_frsize)
                    .saturating_sub(TEMP_SPACE_RESERVE)
            {
                return Err(std::io::Error::from(std::io::ErrorKind::StorageFull).into());
            }
            digest.update(&chunk);
            file.write_all(&chunk).await?;
        }
        file.flush().await?;
        if hex::encode(digest.finalize()) != self.checksum.hex() {
            return Err(Error::InvalidSource);
        }
        Ok(size)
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
