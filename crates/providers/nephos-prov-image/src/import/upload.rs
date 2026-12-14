//! Stages streamed uploads and keeps their bytes with the pending build.

use std::path::Path;

use futures::{TryStream, stream};
use sqlx::{PgPool, postgres::types::Oid};
use tokio::{
    fs::File,
    io::{AsyncReadExt, AsyncSeekExt, BufReader},
};
use uuid::Uuid;

use crate::download::{Checksum, ChecksumAlgorithm};

use super::{
    Error, format,
    source::{MAX_SOURCE_BYTES, TEMP_SPACE_RESERVE, image_format, stage_stream},
    transfer::{TransferSource, filename},
};

const BLOCK_BYTES: usize = 1024 * 1024;

/// A fully received, validated project image awaiting database admission.
pub struct StagedUpload {
    file: File,
    format: &'static str,
    size: u64,
    digest: String,
}

impl StagedUpload {
    /// Receives a raw image stream into a temporary file that is removed on drop.
    pub async fn receive(
        image_type: &str,
        stream: impl TryStream<Ok = impl AsRef<[u8]>, Error = Error>,
        max_bytes: u64,
        directory: &Path,
    ) -> Result<Self, Error> {
        let format = image_format(image_type).ok_or(Error::InvalidSource)?;
        let mut file = File::from_std(tempfile::tempfile_in(directory)?);
        let max_bytes = max_bytes.min(MAX_SOURCE_BYTES);
        // The worker may use the same filesystem to stage a pending upload.
        // Keep room for an image at the configured ceiling in addition to
        // the normal filesystem reserve for processes using this directory.
        let (size, digest) = stage_stream(
            stream,
            &mut file,
            max_bytes,
            TEMP_SPACE_RESERVE + max_bytes,
            directory,
        )
        .await?;
        file.rewind().await?;
        format::validate(format, BufReader::new(&mut file)).await?;
        file.rewind().await?;
        Ok(Self {
            file,
            format,
            size,
            digest,
        })
    }

    /// The normalized format used by the import worker.
    pub fn format(&self) -> &'static str {
        self.format
    }

    /// The digest in the same representation as a downloaded build.
    pub fn stored_checksum(&self) -> String {
        format!("sha256:{}", self.digest)
    }

    /// The exact number of bytes received.
    pub fn size(&self) -> i64 {
        self.size as i64
    }

    /// Copies the accepted bytes into the same transaction as the build and job.
    pub async fn store(
        mut self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    ) -> Result<Oid, Error> {
        let oid = sqlx::query_scalar("select lo_create(0)")
            .fetch_one(&mut **tx)
            .await?;
        let mut buffer = vec![0; BLOCK_BYTES];
        for offset in (0..self.size()).step_by(BLOCK_BYTES) {
            let len = ((self.size() - offset) as usize).min(buffer.len());
            self.file.read_exact(&mut buffer[..len]).await?;
            sqlx::query("select lo_put($1, $2, $3)")
                .bind(oid)
                .bind(offset)
                .bind(&buffer[..len])
                .execute(&mut **tx)
                .await?;
        }
        Ok(oid)
    }
}

pub(super) struct StoredUpload {
    pub oid: Oid,
    pub format: String,
    pub size: i64,
    pub checksum: Checksum,
}

#[async_trait::async_trait]
impl TransferSource for StoredUpload {
    fn filename(&self, build: Uuid) -> String {
        filename(build, &self.format)
    }

    fn checksum(&self) -> &Checksum {
        &self.checksum
    }

    async fn stage(&self, pool: &PgPool) -> Result<(File, u64), Error> {
        let size = u64::try_from(self.size).map_err(|_| Error::InvalidSource)?;
        let stream = stream::try_unfold(0, |offset| async move {
            if offset >= self.size {
                return Ok(None);
            }
            let len = (self.size - offset).min(BLOCK_BYTES as i64) as i32;
            let bytes: Vec<u8> = sqlx::query_scalar("select lo_get($1, $2, $3)")
                .bind(self.oid)
                .bind(offset)
                .bind(len)
                .fetch_one(pool)
                .await?;
            if bytes.len() != len as usize {
                return Err(Error::InvalidSource);
            }
            Ok(Some((bytes, offset + i64::from(len))))
        });
        let directory = std::env::temp_dir();
        let mut file = File::from_std(tempfile::tempfile_in(&directory)?);
        let (actual, digest) = stage_stream(
            stream,
            &mut file,
            MAX_SOURCE_BYTES,
            TEMP_SPACE_RESERVE,
            &directory,
        )
        .await?;
        if actual != size || digest != self.checksum.hex() {
            return Err(Error::InvalidSource);
        }
        file.rewind().await?;
        Ok((file, size))
    }
}

pub(super) fn upload_checksum(hex: &str) -> Result<Checksum, Error> {
    Checksum::new(ChecksumAlgorithm::Sha256, hex).map_err(|_| Error::InvalidSource)
}
