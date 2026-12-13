//! Wire types and creation parameters for Proxmox SDN zones.

use serde::Deserialize;

use super::names::{self, Form, flex_u32, split_list};
use crate::error::{Error, Result};

/// What to create for a VPC: an `evpn` zone with its own VRF.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZoneSpec {
    /// Zone ID: [`SDN_PREFIX`] + up to 6 of `a-z0-9`.
    pub id: String,
    /// The EVPN controller the cluster already has. Shared by every zone, so
    /// Nephos refers to it and never creates or changes it.
    pub controller: String,
    /// The VRF VXLAN ID (NET-01), unique per zone.
    pub vrf_vxlan: u32,
    /// Exit nodes (NET-04). Empty: none.
    pub exit_nodes: Vec<String>,
    /// The preferred exit node; must be one of `exit_nodes`.
    pub exit_node_primary: Option<String>,
    /// Nodes the zone spans. Empty: every node.
    pub nodes: Vec<String>,
}

/// A zone as Proxmox lists it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(from = "ZoneRaw")]
pub struct Zone {
    /// Zone ID.
    pub id: String,
    /// Zone type, `evpn` for every Nephos zone.
    pub kind: String,
    /// VRF VXLAN ID.
    pub vrf_vxlan: Option<u32>,
    /// EVPN controller ID.
    pub controller: Option<String>,
    /// Exit nodes.
    pub exit_nodes: Vec<String>,
    /// The preferred exit node.
    pub exit_node_primary: Option<String>,
    /// Nodes the zone spans. Empty means every node.
    pub nodes: Vec<String>,
}

#[derive(Deserialize)]
struct ZoneRaw {
    zone: String,
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(rename = "vrf-vxlan", default, deserialize_with = "flex_u32")]
    vrf_vxlan: Option<u32>,
    controller: Option<String>,
    exitnodes: Option<String>,
    #[serde(rename = "exitnodes-primary")]
    exit_node_primary: Option<String>,
    nodes: Option<String>,
}

impl From<ZoneRaw> for Zone {
    fn from(r: ZoneRaw) -> Self {
        Zone {
            id: r.zone,
            kind: r.kind,
            vrf_vxlan: r.vrf_vxlan,
            controller: r.controller,
            exit_nodes: split_list(r.exitnodes.as_deref()),
            exit_node_primary: r.exit_node_primary,
            nodes: split_list(r.nodes.as_deref()),
        }
    }
}

impl ZoneSpec {
    pub(super) fn validate(&self) -> Result<()> {
        names::owned_zone(&self.id)?;
        names::name("controller", &self.controller)?;
        names::vni("VRF VXLAN ID", self.vrf_vxlan)?;
        names::node_list("exit nodes", &self.exit_nodes, false)?;
        names::node_list("nodes", &self.nodes, false)?;
        if let Some(p) = &self.exit_node_primary
            && !self.exit_nodes.contains(p)
        {
            return Err(Error::Config(format!(
                "primary exit node `{p}` is not an exit node"
            )));
        }
        Ok(())
    }

    pub(super) fn form(&self) -> Result<Form> {
        let mut f = Form::new();
        f.put("type", "evpn")
            .put("zone", &self.id)
            .put("controller", &self.controller)
            .put("vrf-vxlan", self.vrf_vxlan);
        if !self.exit_nodes.is_empty() {
            f.put(
                "exitnodes",
                names::node_list("exit nodes", &self.exit_nodes, true)?,
            );
        }
        f.put_opt("exitnodes-primary", self.exit_node_primary.as_deref());
        if !self.nodes.is_empty() {
            f.put("nodes", names::node_list("nodes", &self.nodes, true)?);
        }
        Ok(f)
    }
}
