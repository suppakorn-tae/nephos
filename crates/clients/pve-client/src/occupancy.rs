//! Read-only cluster-wide VMID occupancy without exposing guest details.

use serde_json::Value;

use crate::client::PveClient;
use crate::error::{Error, Result};

/// Whether any guest config (VM or container, any pool or node) holds a VMID.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VmidOccupancy {
    /// No guest config holds the VMID.
    Free,
    /// A guest config holds the VMID, including on an offline node.
    Occupied,
}

impl PveClient {
    /// Check whether a VMID in the Nephos range is in use, without exposing guest details (ISO-01).
    /// The result describes the VMID at the time of the check.
    pub async fn vmid_occupancy(&self, vmid: u32) -> Result<VmidOccupancy> {
        self.config.guard.check_vmid(vmid)?;
        let cluster = self.cluster_status().await.map_err(redact_response)?;
        if !cluster.quorate {
            return Err(Error::Decode("cluster lacks quorum".into()));
        }

        // nextid checks the cluster's guest IDs independently of VM.Audit.
        let requested = vmid.to_string();
        let result: Result<Value> = self
            .get(&["cluster", "nextid"], &[("vmid", requested.clone())])
            .await;
        match result {
            Ok(data)
                if data.as_u64() == Some(u64::from(vmid))
                    || data.as_str() == Some(requested.as_str()) =>
            {
                Ok(VmidOccupancy::Free)
            }
            Ok(_) => Err(Error::Decode(
                "nextid did not return the requested VMID".into(),
            )),
            Err(Error::Api {
                status: 400,
                ref message,
            }) if vmid_already_exists(message, vmid) => Ok(VmidOccupancy::Occupied),
            Err(error) => Err(redact_response(error)),
        }
    }
}

fn vmid_already_exists(message: &str, vmid: u32) -> bool {
    let exists = format!("VM {vmid} already exists");
    let in_use = format!("guest ID {vmid} is already in use");
    let is_conflict = |detail: &str| [exists.as_str(), in_use.as_str()].contains(&detail.trim());

    if is_conflict(message) {
        return true;
    }
    // The HTTP layer appends Proxmox's JSON field errors to the response message.
    message
        .find(" {")
        .and_then(|start| serde_json::from_str::<Value>(&message[start + 1..]).ok())
        .is_some_and(|errors| errors["vmid"].as_str().is_some_and(is_conflict))
}

fn redact_response(error: Error) -> Error {
    // API and deserialization errors can contain server-provided guest details.
    match error {
        Error::Api { status, .. } => Error::Api {
            status,
            message: "VMID occupancy request failed".into(),
        },
        Error::Decode(_) => Error::Decode("invalid VMID occupancy response".into()),
        other => other,
    }
}
