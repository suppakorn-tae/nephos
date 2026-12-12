//! Submit checksummed storage downloads and recover active project downloads.

use serde::Deserialize;

use super::{DownloadUrlRequest, StorageContent, valid_filename, valid_storage};
use crate::client::upid_from;
use crate::{Error, PveClient, Result, Upid};

#[derive(Deserialize)]
struct DownloadTask {
    upid: String,
}

impl PveClient {
    /// Resume the active download of a build's unique file on its reserved
    /// node, or submit it if the task and final volume are both absent.
    pub async fn download_project_image(&self, req: &DownloadUrlRequest) -> Result<Option<Upid>> {
        valid_storage(&req.node, "node")?;
        valid_storage(&req.storage, "storage")?;
        if req.content != StorageContent::Import
            || !valid_filename(&req.filename, req.content)
            || !req.filename.rsplit_once('.').is_some_and(|(name, _)| {
                name.strip_prefix("nephos-")
                    .is_some_and(|id| uuid::Uuid::parse_str(id).is_ok())
            })
        {
            return Err(Error::Config("invalid project image download name".into()));
        }
        // Proxmox uses the filename as the download worker ID. Look before
        // the volume check so a task finishing between reads is still covered.
        let tasks: Vec<DownloadTask> = self
            .get(
                &["nodes", &req.node, "tasks"],
                &[
                    ("source", "active".into()),
                    ("typefilter", "download".into()),
                    ("limit", i32::MAX.to_string()),
                ],
            )
            .await?;
        for task in tasks {
            let mut parts = task.upid.split(':');
            if parts.nth(1) == Some(req.node.as_str())
                && parts.nth(3) == Some("download")
                && parts.next() == Some(req.filename.as_str())
            {
                return Upid::parse(&task.upid).map(Some);
            }
        }
        self.download_url(req).await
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
