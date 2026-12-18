//! Deletes one backup archive of a Nephos VM, for the project teardown that reclaims what a deleted project left on backup storage.

use reqwest::Method;

use crate::backup::backup_vmid;
use crate::client::{PveClient, upid_from};
use crate::error::{Error, Result};
use crate::guard::valid_name;
use crate::storage::valid_volume_id;
use crate::task::Upid;

impl PveClient {
    /// Delete the backup archive `volid` that Nephos recorded for VMID `vmid`.
    ///
    /// The VM is usually gone by now, so the guard is the archive's own name:
    /// `vmid` must be in the Nephos range (ISO-01), and `volid` must be a
    /// `vzdump` archive of exactly that VMID in the `backup/` directory of
    /// `storage`. Anything else is refused before any request is sent, so an
    /// archive of a non-Nephos VM, an image or any other volume is never
    /// deleted. Backup storage is cluster-wide in Nephos, but the content call
    /// needs a node: the archive is looked for on every online node.
    ///
    /// Retry-safe: `None` once the archive is gone. A missing archive only
    /// counts as gone when every node answered and is online; otherwise it may
    /// sit on a node that cannot be asked, and the call fails so the caller
    /// keeps waiting (fail closed). A protected archive is refused by Proxmox
    /// and stays.
    pub async fn delete_backup(
        &self,
        storage: &str,
        volid: &str,
        vmid: u32,
    ) -> Result<Option<Upid>> {
        self.config.guard.check_vmid(vmid)?;
        if !valid_name(storage) {
            return Err(Error::Config(format!("invalid storage `{storage}`")));
        }
        let own = valid_volume_id(volid)
            && volid
                .strip_prefix(storage)
                .and_then(|rest| rest.strip_prefix(":backup/"))
                .is_some_and(|file| !file.contains('/'))
            && backup_vmid(volid) == Some(vmid);
        if !own {
            return Err(Error::Config(format!(
                "`{volid}` is not a backup archive of VMID {vmid} on storage `{storage}`"
            )));
        }
        let mut unsure = false;
        for node in self.nodes().await? {
            if node.status != "online" || !valid_name(&node.node) {
                unsure = true;
                continue;
            }
            let archives = match self.list_backups(&node.node, storage).await {
                Ok(archives) => archives,
                // The storage may not be enabled on this node.
                Err(_) => {
                    unsure = true;
                    continue;
                }
            };
            if archives.iter().any(|a| a.volid == volid && a.vmid == vmid) {
                let upid = self
                    .send(
                        Method::DELETE,
                        &["nodes", &node.node, "storage", storage, "content", volid],
                        &[],
                        &[],
                    )
                    .await?;
                return Ok(Some(upid_from(&upid)?));
            }
        }
        if unsure {
            return Err(Error::Config(format!(
                "cannot tell whether `{volid}` is gone: not every node could be asked"
            )));
        }
        Ok(None)
    }
}
