//! Wire types and creation parameters for Proxmox SDN zones.

use reqwest::Method;
use serde::Deserialize;
use serde_json::Value;

use super::names::{self, Form, VNI_MAX, flex_bool, flex_u32, split_list};
use crate::client::PveClient;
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

/// What [`PveClient::update_zone`] found and did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ZoneUpdate {
    /// The exit nodes were changed (staged, not applied yet).
    Changed,
    /// The zone already has these exit nodes and primary; nothing was sent.
    Unchanged,
    /// The zone does not exist; nothing was sent.
    Missing,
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
    /// Other settings supported by the EVPN zone plugin.
    pub settings: ZoneSettings,
}

/// Optional zone overrides, with absent values left to Proxmox defaults.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct ZoneSettings {
    pub ipam: Option<String>,
    #[serde(default, deserialize_with = "flex_u32")]
    pub mtu: Option<u32>,
    pub rt_import: Option<String>,
    pub rt_export: Option<String>,
    pub dns: Option<String>,
    pub reversedns: Option<String>,
    pub dnszone: Option<String>,
    #[serde(default)]
    pub secondary_controllers: Vec<String>,
    #[serde(default, deserialize_with = "flex_u32")]
    pub vxlan_port: Option<u32>,
    #[serde(default, deserialize_with = "flex_bool")]
    pub advertise_subnets: bool,
    #[serde(default, deserialize_with = "flex_bool")]
    pub disable_arp_nd_suppression: bool,
    #[serde(default, deserialize_with = "flex_bool")]
    pub exitnodes_local_routing: bool,
    #[serde(default, deserialize_with = "flex_bool")]
    pub bridge_disable_mac_learning: bool,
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
    #[serde(flatten)]
    settings: ZoneSettings,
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
            settings: r.settings,
        }
    }
}

impl Zone {
    /// A partial row proves presence but cannot establish configuration drift.
    pub fn has_required_fields(&self) -> bool {
        !self.kind.is_empty()
            && (self.kind != "evpn"
                || (self.controller.as_ref().is_some_and(|id| !id.is_empty())
                    && self
                        .vrf_vxlan
                        .is_some_and(|vni| (1..=VNI_MAX).contains(&vni))))
    }
}

impl PveClient {
    /// List the applied Nephos zones, including zones with pending edits or removal.
    pub async fn list_running_zones(&self) -> Result<Vec<Zone>> {
        let zones: Vec<Zone> = self
            .get(&["cluster", "sdn", "zones"], &[("running", "1".into())])
            .await?;
        Ok(zones
            .into_iter()
            .filter(|z| names::is_zone(&z.id))
            .collect())
    }

    /// Stage a change of an existing Nephos zone's exit nodes and primary exit
    /// node, so a zone in use is not deleted and recreated. Only `exitnodes`
    /// and `exitnodes-primary` are sent: the controller and the VRF VXLAN ID
    /// are never changed, and a spec that disagrees with the zone on either is
    /// an error. An empty exit-node list is refused (a zone must keep its
    /// egress). Repeating it is a no-op ([`ZoneUpdate::Unchanged`]); a missing
    /// zone is [`ZoneUpdate::Missing`]. The caller applies the SDN afterwards
    /// (AD-05), like for every staged edit.
    pub async fn update_zone(&self, spec: &ZoneSpec) -> Result<ZoneUpdate> {
        spec.validate()?;
        let exit_nodes = names::node_list("exit nodes", &spec.exit_nodes, true)?;
        let Some(zone) = self
            .all_zones()
            .await?
            .into_iter()
            .find(|z| z.id == spec.id)
        else {
            return Ok(ZoneUpdate::Missing);
        };
        super::check_evpn(&zone)?;
        if zone.vrf_vxlan != Some(spec.vrf_vxlan) {
            return Err(Error::Config(format!(
                "zone `{}` exists with VRF VXLAN ID {:?}, not {}",
                zone.id, zone.vrf_vxlan, spec.vrf_vxlan
            )));
        }
        if zone.controller.as_deref() != Some(spec.controller.as_str()) {
            return Err(Error::Config(format!(
                "zone `{}` uses controller {:?}, not `{}`",
                zone.id, zone.controller, spec.controller
            )));
        }
        let same_nodes = zone.exit_nodes.len() == spec.exit_nodes.len()
            && spec.exit_nodes.iter().all(|n| zone.exit_nodes.contains(n));
        if same_nodes && zone.exit_node_primary == spec.exit_node_primary {
            return Ok(ZoneUpdate::Unchanged);
        }
        let mut form = Form::new();
        form.put("exitnodes", exit_nodes);
        match &spec.exit_node_primary {
            Some(p) => form.put("exitnodes-primary", p),
            None => form.put("delete", "exitnodes-primary"),
        };
        self.send(
            Method::PUT,
            &["cluster", "sdn", "zones", &spec.id],
            &[],
            form.as_slice(),
        )
        .await?;
        Ok(ZoneUpdate::Changed)
    }

    /// Whether a zone would be visible in listings to the current token.
    pub async fn can_list_zone(&self, id: &str) -> Result<bool> {
        names::owned_zone(id)?;
        let path = format!("/sdn/zones/{id}");
        let permissions: Value = self
            .get(&["access", "permissions"], &[("path", path.clone())])
            .await?;
        // A privilege's value is a propagation flag. A local grant suffices
        // at this exact path, including when the response represents it as 0.
        Ok(["SDN.Audit", "SDN.Allocate"].iter().any(|privilege| {
            let grant = &permissions[&path][*privilege];
            grant.is_boolean() || matches!(grant.as_u64(), Some(0 | 1))
        }))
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
