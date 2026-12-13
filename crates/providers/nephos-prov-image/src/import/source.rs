//! URL admission and streamed validation for project image sources.

use std::{io, sync::Arc, time::Duration};

use futures::{StreamExt, TryStream, TryStreamExt};

use reqwest::{Client, Url, header, redirect};
use rustix::fs::{FallocateFlags, FlockOperation, fallocate, flock, fstatvfs};
use sha2::{Digest, Sha256};
use tokio::fs::File;
use tokio::io::{AsyncSeekExt, AsyncWriteExt, BufReader};

use crate::download::{Checksum, ChecksumAlgorithm};

use super::{Error, TASK_TIMEOUT, format};

/// Maximum size of a project image source, in bytes.
pub const MAX_SOURCE_BYTES: u64 = 32 * 1024 * 1024 * 1024;
pub(super) const TEMP_SPACE_RESERVE: u64 = 512 * 1024 * 1024;

/// A validated import source and its required SHA-256 digest.
pub struct Source {
    pub(super) url: Url,
    pub(super) checksum: Checksum,
    extension: &'static str,
    pub(super) max_bytes: u64,
    can_fetch: bool,
}

impl Source {
    /// Accepts direct image links on the deployment's trusted HTTPS origin.
    pub fn parse(url: &str, sha256: &str, origin: &Url) -> Result<Self, &'static str> {
        let source = Self::from_stored(url, sha256, Some(origin))?;
        if !source.can_fetch {
            return Err("use a direct HTTPS URL on the configured image import origin");
        }
        Ok(source)
    }

    // A pinned transfer can be reconciled from its filename and checksum
    // even after the configured origin stops authorizing another fetch.
    pub(super) fn from_stored(
        url: &str,
        sha256: &str,
        origin: Option<&Url>,
    ) -> Result<Self, &'static str> {
        let url = (url.len() <= 2048)
            .then(|| Url::parse(url).ok())
            .flatten()
            .filter(|url| {
                url.scheme() == "https"
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.query().is_none()
                    && url.fragment().is_none()
            })
            .ok_or("use a direct HTTPS URL on the configured image import origin")?;
        let extension = url
            .path()
            .rsplit_once('.')
            .and_then(|(_, ext)| image_format(ext))
            .ok_or("image URL must end in .qcow2, .raw, .img or .ova")?;
        let checksum = Checksum::new(ChecksumAlgorithm::Sha256, sha256)
            .map_err(|_| "sha256 must contain 64 hexadecimal digits")?;
        Ok(Self {
            can_fetch: origin.is_some_and(|origin| url.origin() == origin.origin()),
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
        super::transfer::filename(build_id, self.extension)
    }

    pub(super) async fn stage(&self) -> Result<(File, u64), Error> {
        if !self.can_fetch {
            return Err(Error::InvalidSource);
        }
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
        let status = response.status();
        if status.is_server_error() || matches!(status.as_u16(), 408 | 429) {
            return Err(Error::SourceUnavailable(status));
        }
        if status != reqwest::StatusCode::OK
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
        let (size, digest) = stage_stream(
            response.bytes_stream().map_err(Error::from),
            file,
            self.max_bytes,
            TEMP_SPACE_RESERVE,
            &std::env::temp_dir(),
        )
        .await
        .map_err(|error| match error {
            Error::SizeLimit => Error::InvalidSource,
            other => other,
        })?;
        if digest != self.checksum.hex() {
            return Err(Error::InvalidSource);
        }
        Ok(size)
    }
}

pub(super) fn image_format(value: &str) -> Option<&'static str> {
    match value.to_ascii_lowercase().as_str() {
        "qcow2" => Some("qcow2"),
        "raw" | "img" => Some("raw"),
        "ova" => Some("ova"),
        _ => None,
    }
}

pub(super) async fn stage_stream(
    stream: impl TryStream<Ok = impl AsRef<[u8]>, Error = Error>,
    file: &mut File,
    max_bytes: u64,
    reserve_bytes: u64,
    directory: &std::path::Path,
) -> Result<(u64, String), Error> {
    let mut digest = Sha256::new();
    let mut reservation = StagingSpace::new(file).await?;
    let mut size = 0u64;
    let mut stream = std::pin::pin!(stream.into_stream());
    while let Some(chunk) = stream.next().await.transpose()? {
        let bytes = chunk.as_ref();
        size = size.saturating_add(bytes.len() as u64);
        if size > max_bytes {
            return Err(Error::SizeLimit);
        }
        reservation.reserve(size, reserve_bytes, directory).await?;
        digest.update(bytes);
        file.write_all(bytes).await?;
    }
    file.flush().await?;
    Ok((size, hex::encode(digest.finalize())))
}

struct StagingSpace {
    file: Arc<std::fs::File>,
    reserved: u64,
}

impl StagingSpace {
    async fn new(file: &File) -> io::Result<Self> {
        Ok(Self {
            file: Arc::new(file.try_clone().await?.into_std().await),
            reserved: 0,
        })
    }

    async fn reserve(
        &mut self,
        size: u64,
        floor: u64,
        directory: &std::path::Path,
    ) -> io::Result<()> {
        if size <= self.reserved {
            return Ok(());
        }
        let file = self.file.clone();
        let reserved = self.reserved;
        let directory = directory.to_owned();
        self.reserved = tokio::task::spawn_blocking(move || -> io::Result<u64> {
            // Every worker stages on the temp directory's filesystem. Hold its
            // lock until the allocation is visible to the next fstatvfs.
            let directory = std::fs::File::open(directory)?;
            flock(&directory, FlockOperation::LockExclusive)?;
            let space = fstatvfs(&*file)?;
            let end = size.div_ceil(space.f_frsize) * space.f_frsize;
            let bytes = end - reserved;
            let available = space.f_bavail.saturating_mul(space.f_frsize);
            if bytes > available.saturating_sub(floor) {
                return Err(io::ErrorKind::StorageFull.into());
            }
            // Allocation survives buffered writes and is released automatically
            // with the anonymous file, including when a worker is cancelled.
            fallocate(&*file, FallocateFlags::KEEP_SIZE, reserved, bytes)?;
            Ok(end)
        })
        .await
        .map_err(io::Error::other)??;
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

#[cfg(test)]
mod tests {
    use std::os::unix::fs::MetadataExt;

    use super::*;

    #[tokio::test]
    async fn staging_allocates_blocks_before_writing_and_preserves_the_floor() {
        let file = File::from_std(tempfile::tempfile().unwrap());
        let mut space = StagingSpace::new(&file).await.unwrap();
        let directory = std::env::temp_dir();
        space
            .reserve(5, TEMP_SPACE_RESERVE, &directory)
            .await
            .unwrap();
        let metadata = file.metadata().await.unwrap();
        assert_eq!(metadata.len(), 0);
        assert!(metadata.blocks() * 512 >= space.reserved);
        let reserved = space.reserved;
        assert_eq!(
            space
                .reserve(reserved + 1, u64::MAX, &directory)
                .await
                .unwrap_err()
                .kind(),
            io::ErrorKind::StorageFull
        );
        assert_eq!(space.reserved, reserved);
    }
}
