//! Proxmox task IDs (UPIDs).

use std::fmt;

use crate::error::{Error, Result};
use crate::guard::valid_name;
use crate::types::TaskStatus;

/// A Proxmox task ID: `UPID:<node>:<pid>:<pstart>:<starttime>:<type>:<id>:<user>:`.
///
/// Store it before waiting (ARC-03): after a crash, wait on the same task
/// instead of starting another.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Upid {
    raw: String,
    node: String,
}

impl Upid {
    /// Parse and validate a UPID string.
    pub fn parse(raw: &str) -> Result<Self> {
        let bad = || Error::InvalidUpid(raw.to_owned());
        let parts: Vec<&str> = raw.split(':').collect();
        if parts.len() < 8 || parts[0] != "UPID" || !valid_name(parts[1]) {
            return Err(bad());
        }
        // pid, pstart and starttime are hex numbers
        if !parts[2..5]
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return Err(bad());
        }
        if raw
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == '/')
        {
            return Err(bad());
        }
        Ok(Self {
            raw: raw.to_owned(),
            node: parts[1].to_owned(),
        })
    }

    /// The node the task runs on.
    pub fn node(&self) -> &str {
        &self.node
    }

    /// The task ID as Proxmox writes it.
    pub fn as_str(&self) -> &str {
        &self.raw
    }
}

impl fmt::Display for Upid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.raw)
    }
}

impl crate::PveClient {
    /// Current state of a task, or `Error::TaskMissing` if its record is gone.
    pub async fn task_status(&self, upid: &Upid) -> Result<TaskStatus> {
        match self
            .get(
                &["nodes", upid.node(), "tasks", upid.as_str(), "status"],
                &[],
            )
            .await
        {
            Err(Error::Api {
                status: 400,
                message,
            }) if message.contains(r#""upid":"no such task""#) => Err(Error::TaskMissing {
                upid: upid.to_string(),
            }),
            result => result,
        }
    }

    /// Check whether Proxmox reports active tasks for a managed-range VMID
    /// on the given node.
    pub async fn node_has_active_tasks(&self, node: &str, vmid: u32) -> Result<bool> {
        Ok(!self.node_active_tasks(node, vmid).await?.is_empty())
    }

    /// Whether tasks other than read-only console proxies are active on a VM.
    pub async fn node_has_active_vm_mutations(&self, node: &str, vmid: u32) -> Result<bool> {
        Ok(self
            .node_active_tasks(node, vmid)
            .await?
            .iter()
            .any(|task| task.get("type").and_then(serde_json::Value::as_str) != Some("vncproxy")))
    }

    async fn node_active_tasks(&self, node: &str, vmid: u32) -> Result<Vec<serde_json::Value>> {
        self.guard().check_vmid(vmid)?;
        if !valid_name(node) || matches!(node, "." | "..") {
            return Err(Error::Config("invalid task node".into()));
        }
        self.get(
            &["nodes", node, "tasks"],
            &[("vmid", vmid.to_string()), ("source", "active".into())],
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOOD: &str = "UPID:node-1:0003A2F1:00F4B5C2:6750A1B3:qmclone:10001:nephos@pve!panel:";

    #[test]
    fn parses_node_and_roundtrips() {
        let u = Upid::parse(GOOD).unwrap();
        assert_eq!(u.node(), "node-1");
        assert_eq!(u.to_string(), GOOD);
    }

    #[test]
    fn rejects_garbage() {
        for bad in [
            "",
            "UPID:",
            "UPID:node-1:zz:00:00:qmstart:1:u@pve:",
            "UPID:../x:1:2:3:qmstart:1:u@pve:",
            "TASK:node-1:1:2:3:qmstart:1:u@pve:",
            "UPID:node-1:1:2:3:qmstart:1/2:u@pve:",
        ] {
            assert!(Upid::parse(bad).is_err(), "{bad}");
        }
    }
}
