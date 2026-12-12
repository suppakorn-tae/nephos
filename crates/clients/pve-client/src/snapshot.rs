//! Snapshots of Nephos Virtual Machines.
//!
//! Proxmox keeps the snapshots; Nephos only drives them through the guard:
//! * `list_snapshots` lists the snapshots of a guarded Nephos VM.
//! * `create_snapshot` creates one, with or without the VM's memory state (`vmstate`).
//! * `delete_snapshot` deletes one; deleting a missing snapshot is a clean no-op.
//! * `rollback_snapshot` restores a VM to one of its snapshots.
//!
//! Every VM-level call passes the ISO-01/02 guard first (VMID range, then pool
//! and tag from a fresh read), so a non-Nephos VM is refused before anything is
//! sent. Create, delete and rollback are async tasks: they return the task UPID
//! (delete returns `None` when the snapshot is already gone, so it is safe to
//! retry).

use serde::Deserialize;

use crate::client::{PveClient, upid_from};
use crate::error::{Error, Result};
use crate::task::Upid;
use crate::types::flexible_bool;
use reqwest::Method;

/// One snapshot of a Nephos VM, as `GET .../snapshot` lists it.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct Snapshot {
    /// Snapshot name.
    pub name: String,
    /// Human-readable description, if any.
    #[serde(default)]
    pub description: Option<String>,
    /// Whether the snapshot includes the VM's memory state (RAM).
    #[serde(default, deserialize_with = "flexible_bool")]
    pub vmstate: bool,
}

/// `POST .../snapshot` parameters: create a snapshot, with or without RAM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateSnapshotRequest {
    /// Snapshot name.
    pub snapname: String,
    /// Include the VM's memory state. Defaults to Proxmox's default (`false`).
    pub vmstate: Option<bool>,
    /// Human-readable description.
    pub description: Option<String>,
}

impl PveClient {
    /// List the snapshots of Nephos VM `vmid` (`GET .../snapshot`).
    ///
    /// The VM passes the ISO-01/02 guard first: VMID range, then pool and tag
    /// from a fresh read. A non-Nephos VM is refused before anything is sent.
    pub async fn list_snapshots(&self, vmid: u32) -> Result<Vec<Snapshot>> {
        let vm = self.require_vm(vmid).await?;
        self.get(
            &["nodes", &vm.node, "qemu", &vmid.to_string(), "snapshot"],
            &[],
        )
        .await
    }

    /// Create a snapshot of Nephos VM `vmid` (`POST .../snapshot`).
    ///
    /// Set `req.vmstate` to `Some(true)` to include the VM's memory state
    /// (RAM); `Some(false)` or `None` creates a disk-only snapshot.
    ///
    /// The snapshot name is validated first, then the VM passes the ISO-01/02
    /// guard, so a non-Nephos VM is refused before any mutating request is sent.
    /// Returns the task UPID.
    pub async fn create_snapshot(&self, vmid: u32, req: &CreateSnapshotRequest) -> Result<Upid> {
        validate_snapname(&req.snapname)?;
        let vm = self.require_vm(vmid).await?;
        let mut form = vec![("snapname", req.snapname.clone())];
        if let Some(vmstate) = req.vmstate {
            form.push(("vmstate", if vmstate { "1" } else { "0" }.to_owned()));
        }
        if let Some(description) = &req.description {
            form.push(("description", description.clone()));
        }
        let upid = self
            .send(
                Method::POST,
                &["nodes", &vm.node, "qemu", &vmid.to_string(), "snapshot"],
                &[],
                &form,
            )
            .await?;
        upid_from(&upid)
    }

    /// Delete snapshot `snapname` of Nephos VM `vmid`
    /// (`DELETE .../snapshot/{snapname}`).
    ///
    /// The snapshot name is validated first, then the VM passes the ISO-01/02
    /// guard, so a non-Nephos VM is refused before any mutating request is sent.
    /// When the snapshot is already gone (Proxmox answers 404) this is a clean
    /// `Ok(None)`, safe to retry. Otherwise returns the task UPID.
    pub async fn delete_snapshot(&self, vmid: u32, snapname: &str) -> Result<Option<Upid>> {
        validate_snapname(snapname)?;
        let vm = self.require_vm(vmid).await?;
        let data = match self
            .send(
                Method::DELETE,
                &[
                    "nodes",
                    &vm.node,
                    "qemu",
                    &vmid.to_string(),
                    "snapshot",
                    snapname,
                ],
                &[],
                &[],
            )
            .await
        {
            Err(Error::Api { status: 404, .. }) => return Ok(None),
            Err(e) => return Err(e),
            Ok(data) => data,
        };
        Ok(Some(upid_from(&data)?))
    }

    /// Roll Nephos VM `vmid` back to snapshot `snapname`
    /// (`POST .../snapshot/{snapname}/rollback`).
    ///
    /// The snapshot name is validated first, then the VM passes the ISO-01/02
    /// guard, so a non-Nephos VM is refused before any mutating request is sent.
    /// Returns the task UPID.
    pub async fn rollback_snapshot(&self, vmid: u32, snapname: &str) -> Result<Upid> {
        validate_snapname(snapname)?;
        let vm = self.require_vm(vmid).await?;
        let upid = self
            .send(
                Method::POST,
                &[
                    "nodes",
                    &vm.node,
                    "qemu",
                    &vmid.to_string(),
                    "snapshot",
                    snapname,
                    "rollback",
                ],
                &[],
                &[],
            )
            .await?;
        upid_from(&upid)
    }
}

/// Reject snapshot names that would break the URL path: non-empty, no
/// separators or control characters.
fn validate_snapname(snapname: &str) -> Result<()> {
    if snapname.is_empty()
        || snapname.contains('/')
        || snapname.contains('\0')
        || snapname == "."
        || snapname == ".."
    {
        return Err(Error::Config(format!("invalid snapshot name `{snapname}`")));
    }
    Ok(())
}
