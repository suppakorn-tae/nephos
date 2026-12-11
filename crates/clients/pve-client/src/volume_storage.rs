//! Guarded allocation and deletion of independent local block disks.

use reqwest::Method;
use serde_json::Value;

use crate::client::{PveClient, upid_from};
use crate::error::{Error, Result};
use crate::guard::valid_name;
use crate::storage::StorageVolume;
use crate::task::Upid;

impl PveClient {
    /// Allocate one disk for a VMID reserved exclusively for this volume.
    /// The caller must retain that reservation until the disk is freed and its
    /// deletion task completes. Returns the exact volume ID to persist.
    pub async fn create_volume_disk(
        &self,
        node: &str,
        storage: &str,
        owner_vmid: u32,
        size_gib: u32,
    ) -> Result<String> {
        let volid = self.volume_identity(node, storage, owner_vmid)?;
        if size_gib == 0 || size_gib > i32::MAX as u32 {
            return Err(Error::Config("invalid volume size".into()));
        }
        self.check_volume_storage(node, storage).await?;
        if self
            .find_volume_disk(node, storage, owner_vmid, &volid)
            .await?
        {
            return Ok(volid);
        }
        let filename = format!("vm-{owner_vmid}-disk-0");
        let result: String = self
            .send_form(
                Method::POST,
                &["nodes", node, "storage", storage, "content"],
                &[
                    ("vmid", owner_vmid.to_string()),
                    ("filename", filename),
                    ("size", format!("{size_gib}G")),
                    ("format", "raw".into()),
                ],
            )
            .await?;
        if result != volid {
            return Err(Error::Decode(format!(
                "unexpected allocated volume ID `{result}`"
            )));
        }
        Ok(volid)
    }

    /// Free the exact persisted volume ID. Wait for the returned task before
    /// releasing the reserved VMID. An already absent disk returns `None`.
    pub async fn free_volume_disk(
        &self,
        node: &str,
        storage: &str,
        owner_vmid: u32,
        volid: &str,
    ) -> Result<Option<Upid>> {
        let expected = self.volume_identity(node, storage, owner_vmid)?;
        if volid != expected {
            return Err(Error::Config(format!(
                "volume ID `{volid}` does not match `{expected}`"
            )));
        }
        self.check_volume_storage(node, storage).await?;
        if !self
            .find_volume_disk(node, storage, owner_vmid, volid)
            .await?
        {
            return Ok(None);
        }
        let task = self
            .send(
                Method::DELETE,
                &["nodes", node, "storage", storage, "content", volid],
                &[],
                &[],
            )
            .await?;
        Ok(Some(upid_from(&task)?))
    }

    fn volume_identity(&self, node: &str, storage: &str, owner_vmid: u32) -> Result<String> {
        self.guard().check_vmid(owner_vmid)?;
        if owner_vmid > 999_999_999 || !valid_name(node) || !valid_name(storage) {
            return Err(Error::Config("invalid node, storage or owner VMID".into()));
        }
        Ok(format!("{storage}:vm-{owner_vmid}-disk-0"))
    }

    async fn check_volume_storage(&self, node: &str, storage: &str) -> Result<()> {
        let status: Value = self
            .get(&["nodes", node, "storage", storage, "status"], &[])
            .await?;
        let local = match status.get("shared") {
            None | Some(Value::Bool(false)) => true,
            Some(Value::Number(n)) => n.as_u64() == Some(0),
            _ => false,
        };
        let supported = matches!(
            status.get("type").and_then(Value::as_str),
            Some("lvmthin" | "zfspool")
        );
        if !local || !supported {
            return Err(Error::Config(format!(
                "storage `{storage}` is not local LVM-thin or ZFS"
            )));
        }
        Ok(())
    }

    async fn find_volume_disk(
        &self,
        node: &str,
        storage: &str,
        owner: u32,
        volid: &str,
    ) -> Result<bool> {
        let volumes: Vec<StorageVolume> = self.storage_content(node, storage, None).await?;
        let matches: Vec<_> = volumes.iter().filter(|v| v.volid == volid).collect();
        if matches
            .iter()
            .any(|v| v.vmid != Some(owner) || v.content.as_deref().is_some_and(|c| c != "images"))
            || matches.len() > 1
        {
            return Err(Error::Config(format!(
                "unverified owner or content for `{volid}`"
            )));
        }
        Ok(!matches.is_empty())
    }
}
