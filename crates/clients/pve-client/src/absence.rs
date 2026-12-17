//! Read-only proof that a VMID is held by no guest and no active task on any node.

use std::collections::BTreeSet;

use serde_json::Value;

use crate::client::PveClient;
use crate::error::{Error, Result};
use crate::guard::valid_name;
use crate::occupancy::VmidOccupancy;

/// What a complete, fresh read of the cluster found for a VMID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VmidAbsence {
    /// Quorate cluster, every node answered, no QEMU or LXC guest and no active task.
    Proven,
    /// A guest config, VM or container, holds the VMID.
    GuestFound,
    /// A task for the VMID is running on the named node.
    TaskActive {
        /// The node that reports the task.
        node: String,
    },
}

impl PveClient {
    /// Prove that no guest and no running task holds `vmid` anywhere in the cluster.
    ///
    /// `Ok(VmidAbsence::Proven)` needs every step to succeed: the cluster is
    /// quorate and every node (cluster status and `/nodes` agree) is online,
    /// the cluster-wide occupancy check is free both before and after, no node
    /// lists the VMID as a QEMU or LXC guest, and no node reports an active
    /// task for it. Any failed read, offline or unknown node, or malformed
    /// answer is an `Err`: it is never read as absence. Reads only; guest
    /// details are dropped, only VMIDs are compared.
    pub async fn prove_vmid_absent(&self, vmid: u32) -> Result<VmidAbsence> {
        self.config.guard.check_vmid(vmid)?;
        if self.vmid_occupancy(vmid).await? == VmidOccupancy::Occupied {
            return Ok(VmidAbsence::GuestFound);
        }
        let nodes = self.every_node_online().await?;
        for node in &nodes {
            for kind in ["qemu", "lxc"] {
                if self.node_lists_vmid(node, kind, vmid).await? {
                    return Ok(VmidAbsence::GuestFound);
                }
            }
        }
        for node in &nodes {
            let active = self
                .node_has_active_tasks(node, vmid)
                .await
                .map_err(|_| unavailable(format!("the task list of node `{node}`")))?;
            if active {
                return Ok(VmidAbsence::TaskActive { node: node.clone() });
            }
        }
        // Close the window: the VMID must still be free after the node reads.
        if self.vmid_occupancy(vmid).await? == VmidOccupancy::Occupied {
            return Ok(VmidAbsence::GuestFound);
        }
        Ok(VmidAbsence::Proven)
    }

    /// Node names when the cluster is quorate and every node is online in
    /// both `/cluster/status` and `/nodes`.
    async fn every_node_online(&self) -> Result<Vec<String>> {
        let cluster = self
            .cluster_status()
            .await
            .map_err(|_| unavailable("the cluster status".into()))?;
        if !cluster.quorate {
            return Err(Error::Decode("the cluster has no quorum".into()));
        }
        let listed = self
            .nodes()
            .await
            .map_err(|_| unavailable("the node list".into()))?;
        let known: BTreeSet<&str> = cluster.nodes.iter().map(|n| n.name.as_str()).collect();
        let seen: BTreeSet<&str> = listed.iter().map(|n| n.node.as_str()).collect();
        if known.is_empty() || known != seen {
            return Err(Error::Decode(
                "the cluster status and the node list disagree".into(),
            ));
        }
        if let Some(down) = cluster.nodes.iter().find(|n| !n.online) {
            return Err(Error::Decode(format!("node `{}` is not online", down.name)));
        }
        if let Some(down) = listed.iter().find(|n| n.status != "online") {
            return Err(Error::Decode(format!("node `{}` is not online", down.node)));
        }
        let mut names = Vec::with_capacity(listed.len());
        for node in listed {
            if !valid_name(&node.node) || matches!(node.node.as_str(), "." | "..") {
                return Err(Error::Decode("a node has an invalid name".into()));
            }
            names.push(node.node);
        }
        Ok(names)
    }

    /// Whether `GET /nodes/{node}/{kind}` lists `vmid`. An entry without a
    /// readable VMID makes the whole list untrustworthy.
    async fn node_lists_vmid(&self, node: &str, kind: &str, vmid: u32) -> Result<bool> {
        let entries: Vec<Value> = self
            .get(&["nodes", node, kind], &[])
            .await
            .map_err(|_| unavailable(format!("the {kind} list of node `{node}`")))?;
        let mut found = false;
        for entry in &entries {
            let listed = match entry.get("vmid") {
                Some(Value::Number(n)) => n.as_u64(),
                Some(Value::String(s)) => s.parse().ok(),
                _ => None,
            }
            .ok_or_else(|| Error::Decode(format!("the {kind} list of node `{node}` is invalid")))?;
            found |= listed == u64::from(vmid);
        }
        Ok(found)
    }
}

fn unavailable(what: String) -> Error {
    Error::Decode(format!("could not read {what}"))
}
