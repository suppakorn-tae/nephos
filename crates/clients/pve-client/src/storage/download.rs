//! Transfers checksummed files into Proxmox storage.

use std::{path::Path, time::Duration};

use reqwest::{
    Body, Method,
    multipart::{Form, Part},
};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;

use super::{Checksum, DownloadUrlRequest, StorageContent, valid_filename, valid_storage};
use crate::client::upid_from;
use crate::{Error, PveClient, Result, Upid};

/// The reserved destination and digest of a project image.
pub struct ProjectImage {
    /// Node with access to the target storage.
    pub node: String,
    /// Shared file storage with import content enabled.
    pub storage: String,
    /// Build-specific filename.
    pub filename: String,
    /// SHA-256 of the already validated bytes.
    pub checksum: Checksum,
    /// Length of the already validated bytes.
    pub size: u64,
}

impl ProjectImage {
    /// The volume ID once the transfer completes.
    pub fn volume_id(&self) -> String {
        format!("{}:import/{}", self.storage, self.filename)
    }

    fn validate(&self) -> Result<()> {
        valid_storage(&self.node, "node")?;
        valid_storage(&self.storage, "storage")?;
        if !valid_filename(&self.filename, StorageContent::Import)
            || !self.filename.rsplit_once('.').is_some_and(|(name, _)| {
                name.strip_prefix("nephos-")
                    .is_some_and(|id| uuid::Uuid::parse_str(id).is_ok())
            })
            || self.checksum.algorithm() != super::ChecksumAlgorithm::Sha256
            || self.size == 0
        {
            return Err(Error::Config(
                "invalid project image destination or checksum".into(),
            ));
        }
        Ok(())
    }

    /// Verify the final file through the worker's read-only shared storage mount.
    pub async fn verify_file(&self, directory: &Path) -> Result<bool> {
        self.validate()?;
        let file = tokio::fs::File::open(directory.join(&self.filename))
            .await
            .map_err(image_read_error)?;
        let metadata = file.metadata().await.map_err(image_read_error)?;
        if !metadata.is_file() || metadata.len() != self.size {
            return Ok(false);
        }
        let mut reader = file.take(self.size.saturating_add(1));
        let mut digest = Sha256::new();
        let mut size = 0;
        let mut buffer = vec![0; 64 * 1024];
        loop {
            let count = reader.read(&mut buffer).await.map_err(image_read_error)?;
            if count == 0 {
                break;
            }
            size += count as u64;
            digest.update(&buffer[..count]);
        }
        Ok(size == self.size && hex::encode(digest.finalize()) == self.checksum.hex())
    }
}

fn image_read_error(error: std::io::Error) -> Error {
    Error::Config(format!(
        "could not read project image from shared storage: {error}"
    ))
}

/// The state of a reserved project image transfer.
#[derive(Debug, PartialEq, Eq)]
pub enum ProjectImageTransfer {
    /// No transfer is active and the volume is absent or has invalid bytes.
    Missing,
    /// The volume matches the expected size and SHA-256 and has no active writer.
    Ready,
    /// This build's legacy URL download is still active.
    Downloading(Upid),
    /// An upload from this API token could still be copying the file.
    Copying,
}

#[derive(Deserialize)]
struct StorageTask {
    upid: String,
}

impl PveClient {
    /// Check for active writers before reading the reserved volume. Downloads
    /// were keyed by filename. Proxmox uploads use an anonymous imgcopy
    /// worker on the API node, which can differ from the storage node.
    pub async fn project_image_transfer(
        &self,
        image: &ProjectImage,
        directory: &Path,
    ) -> Result<ProjectImageTransfer> {
        image.validate()?;
        for task in self.active_storage_tasks(&image.node, "download").await? {
            let mut parts = task.upid.split(':');
            if parts.nth(1) == Some(image.node.as_str())
                && parts.nth(3) == Some("download")
                && parts.next() == Some(image.filename.as_str())
            {
                return Upid::parse(&task.upid).map(ProjectImageTransfer::Downloading);
            }
        }
        for node in self
            .nodes()
            .await?
            .into_iter()
            .filter(|node| node.status != "offline")
        {
            let uploads = self.active_storage_tasks(&node.node, "imgcopy").await?;
            if uploads
                .iter()
                .any(|task| task.upid.split(':').nth(7) == Some(self.config.token_id.as_str()))
            {
                return Ok(ProjectImageTransfer::Copying);
            }
        }
        let volume = image.volume_id();
        let exists = self
            .storage_content(&image.node, &image.storage, Some(StorageContent::Import))
            .await?
            .iter()
            .any(|entry| entry.volid == volume);
        Ok(if exists && image.verify_file(directory).await? {
            ProjectImageTransfer::Ready
        } else {
            ProjectImageTransfer::Missing
        })
    }

    async fn active_storage_tasks(&self, node: &str, kind: &str) -> Result<Vec<StorageTask>> {
        self.get(
            &["nodes", node, "tasks"],
            &[
                ("source", "active".into()),
                ("typefilter", kind.into()),
                ("limit", i32::MAX.to_string()),
            ],
        )
        .await
    }

    /// Send the already validated file. PVE receives bytes and a checksum,
    /// without a source URL that it could fetch or follow through redirects.
    pub async fn upload_project_image(
        &self,
        image: &ProjectImage,
        body: Body,
        timeout: Duration,
    ) -> Result<Upid> {
        image.validate()?;
        let form = Form::new()
            .text("content", StorageContent::Import.as_str())
            .text("checksum-algorithm", image.checksum.algorithm().as_str())
            .text("checksum", image.checksum.hex().to_owned())
            .part(
                "filename",
                Part::stream_with_length(body, image.size).file_name(image.filename.clone()),
            );
        let request = self
            .request(
                Method::POST,
                &["nodes", &image.node, "storage", &image.storage, "upload"],
            )?
            .timeout(timeout)
            .multipart(form);
        self.verify_write_quorum().await?;
        upid_from(&Self::response(request).await?)
    }

    /// Import a file with `POST .../download-url` (IMG-06).
    ///
    /// Retry-safe: when the target volume is already there, the download is not
    /// started again and `None` is returned. Proxmox verifies the checksum; a
    /// mismatch fails the task and the volume is not kept.
    pub async fn download_url(&self, req: &DownloadUrlRequest) -> Result<Option<Upid>> {
        req.validate()?;
        let volume = req.volume_id();
        if self
            .storage_content(&req.node, &req.storage, Some(req.content))
            .await?
            .iter()
            .any(|v| v.volid == volume)
        {
            return Ok(None);
        }
        let form = vec![
            ("url", req.url.clone()),
            ("content", req.content.as_str().to_owned()),
            ("filename", req.filename.clone()),
            ("checksum", req.checksum.hex().to_owned()),
            (
                "checksum-algorithm",
                req.checksum.algorithm().as_str().to_owned(),
            ),
            (
                "verify-certificates",
                if req.verify_tls { "1" } else { "0" }.to_owned(),
            ),
        ];
        let upid = self
            .send(
                reqwest::Method::POST,
                &["nodes", &req.node, "storage", &req.storage, "download-url"],
                &[],
                &form,
            )
            .await?;
        Ok(Some(upid_from(&upid)?))
    }
}
