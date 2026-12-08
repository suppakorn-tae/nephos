//! SDN: EVPN zones, VNets and subnets, and the cluster-wide apply (NET-01,
//! NET-06, AD-05).
//!
//! Nephos only touches objects whose ID starts with [`SDN_PREFIX`]. A foreign ID
//! is refused with [`GuardViolation::NotOwned`](crate::GuardViolation) before
//! any request is sent, listings drop foreign objects, and an existing object is
//! re-read before it is changed or deleted. Every `ensure_*` creates only when
//! the object is absent and every `delete_*` deletes only when it is present, so
//! each step is safe to repeat (ARC-03). Both return `true` when they changed
//! something.
//!
//! Edits are *staged* by Proxmox; nothing is live until [`PveClient::apply_sdn`].
//! One applier batches them (AD-05), so no method here applies on its own.

pub(crate) mod names;

use std::net::Ipv4Addr;

use reqwest::Method;
use serde::Deserialize;

use self::names::{Form, flag, flex_bool, flex_u32, split_list};
pub use self::names::{GROUP_PREFIX, IPSET_PREFIX, SDN_ID_MAX, SDN_PREFIX, VNI_MAX};
use crate::client::PveClient;
use crate::error::{Error, GuardViolation, Result};
use crate::task::Upid;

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
}

impl From<ZoneRaw> for Zone {
    fn from(r: ZoneRaw) -> Self {
        Zone {
            id: r.zone,
            kind: r.kind,
            vrf_vxlan: r.vrf_vxlan,
            controller: r.controller,
            exit_nodes: split_list(r.exitnodes.as_deref()),
        }
    }
}

/// What to create for a subnet's VNet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VnetSpec {
    /// VNet ID: [`SDN_PREFIX`] + up to 6 of `a-z0-9` (NET-08).
    pub id: String,
    /// The Nephos zone it belongs to.
    pub zone: String,
    /// The VNI (NET-06), unique across VNets.
    pub vni: u32,
    /// Readable name shown in Proxmox (printable ASCII, at most 255).
    pub alias: Option<String>,
}

/// A VNet as Proxmox lists it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(from = "VnetRaw")]
pub struct Vnet {
    /// VNet ID.
    pub id: String,
    /// Its zone.
    pub zone: String,
    /// Its VNI.
    pub vni: Option<u32>,
    /// Its alias.
    pub alias: Option<String>,
}

#[derive(Deserialize)]
struct VnetRaw {
    vnet: String,
    #[serde(default)]
    zone: String,
    #[serde(default, deserialize_with = "flex_u32")]
    tag: Option<u32>,
    alias: Option<String>,
}

impl From<VnetRaw> for Vnet {
    fn from(r: VnetRaw) -> Self {
        Vnet {
            id: r.vnet,
            zone: r.zone,
            vni: r.tag,
            alias: r.alias,
        }
    }
}

/// What to create for a VNet's subnet (NET-02: a /24 with the gateway on `.1`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubnetSpec {
    /// The Nephos VNet.
    pub vnet: String,
    /// IPv4 network, host bits zero, `/1` to `/30`: `172.16.1.0/24`.
    pub cidr: String,
    /// The gateway: a host address inside `cidr`.
    pub gateway: Ipv4Addr,
    /// Let Proxmox SNAT the subnet's traffic on the exit nodes.
    pub snat: bool,
}

/// A subnet as Proxmox lists it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(from = "SubnetRaw")]
pub struct Subnet {
    /// Proxmox's subnet ID (`<zone>-<network>-<len>`).
    pub id: String,
    /// `172.16.1.0/24`.
    pub cidr: String,
    /// The gateway, when set.
    pub gateway: Option<String>,
    /// SNAT switched on (`false` when Proxmox does not say).
    pub snat: bool,
}

/// What [`PveClient::update_subnet`] found and did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubnetUpdate {
    /// The SNAT flag was changed (staged, not applied yet).
    Changed,
    /// The subnet already has that SNAT flag; nothing was sent.
    Unchanged,
    /// The VNet has no such subnet; nothing was sent.
    Missing,
}

#[derive(Deserialize)]
struct SubnetRaw {
    #[serde(default)]
    id: String,
    cidr: Option<String>,
    network: Option<String>,
    #[serde(default, deserialize_with = "flex_u32")]
    mask: Option<u32>,
    gateway: Option<String>,
    #[serde(default, deserialize_with = "flex_bool")]
    snat: bool,
}

impl From<SubnetRaw> for Subnet {
    fn from(r: SubnetRaw) -> Self {
        let cidr = r.cidr.unwrap_or_else(|| match (&r.network, r.mask) {
            (Some(n), Some(m)) => format!("{n}/{m}"),
            _ => String::new(),
        });
        Subnet {
            id: r.id,
            cidr,
            gateway: r.gateway,
            snat: r.snat,
        }
    }
}

impl ZoneSpec {
    fn validate(&self) -> Result<()> {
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

    fn form(&self) -> Result<Form> {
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

impl VnetSpec {
    fn validate(&self) -> Result<()> {
        names::owned_vnet(&self.id)?;
        names::owned_zone(&self.zone)?;
        names::vni("VNI", self.vni)?;
        if let Some(a) = &self.alias {
            names::text("alias", a, 255)?;
        }
        Ok(())
    }
}

impl SubnetSpec {
    fn validate(&self) -> Result<(Ipv4Addr, u8)> {
        names::owned_vnet(&self.vnet)?;
        let (net, len) = names::network(&self.cidr)?;
        if !names::host_in(net, len, self.gateway) {
            return Err(Error::Config(format!(
                "gateway {} is not a host address of {}",
                self.gateway, self.cidr
            )));
        }
        Ok((net, len))
    }
}

impl PveClient {
    // ---- zones -------------------------------------------------------------

    async fn all_zones(&self) -> Result<Vec<Zone>> {
        self.get(&["cluster", "sdn", "zones"], &[]).await
    }

    /// The Nephos zones (foreign zones are dropped, ISO-01).
    pub async fn list_zones(&self) -> Result<Vec<Zone>> {
        Ok(self
            .all_zones()
            .await?
            .into_iter()
            .filter(|z| names::is_zone(&z.id))
            .collect())
    }

    /// Stage an EVPN zone. `false` when it already exists. An existing zone with
    /// another VRF VXLAN ID, or a VRF VXLAN ID used by another zone, is an error:
    /// those would put two VPCs in one routing domain (NET-01).
    pub async fn ensure_zone(&self, spec: &ZoneSpec) -> Result<bool> {
        spec.validate()?;
        let form = spec.form()?;
        let zones = self.all_zones().await?;
        if let Some(z) = zones.iter().find(|z| z.id == spec.id) {
            check_evpn(z)?;
            if z.vrf_vxlan != Some(spec.vrf_vxlan) {
                return Err(Error::Config(format!(
                    "zone `{}` exists with VRF VXLAN ID {:?}, not {}",
                    z.id, z.vrf_vxlan, spec.vrf_vxlan
                )));
            }
            return Ok(false);
        }
        if let Some(other) = zones.iter().find(|z| z.vrf_vxlan == Some(spec.vrf_vxlan)) {
            return Err(Error::Config(format!(
                "VRF VXLAN ID {} is used by zone `{}`",
                spec.vrf_vxlan, other.id
            )));
        }
        self.send(
            Method::POST,
            &["cluster", "sdn", "zones"],
            &[],
            form.as_slice(),
        )
        .await?;
        Ok(true)
    }

    /// Stage the removal of a Nephos zone. `false` when it is already gone.
    /// Delete its VNets first.
    pub async fn delete_zone(&self, id: &str) -> Result<bool> {
        names::owned_zone(id)?;
        let Some(z) = self.all_zones().await?.into_iter().find(|z| z.id == id) else {
            return Ok(false);
        };
        check_evpn(&z)?;
        self.send(Method::DELETE, &["cluster", "sdn", "zones", id], &[], &[])
            .await?;
        Ok(true)
    }

    // ---- vnets -------------------------------------------------------------

    async fn all_vnets(&self) -> Result<Vec<Vnet>> {
        self.get(&["cluster", "sdn", "vnets"], &[]).await
    }

    /// The Nephos VNets (foreign VNets are dropped, ISO-01).
    pub async fn list_vnets(&self) -> Result<Vec<Vnet>> {
        Ok(self
            .all_vnets()
            .await?
            .into_iter()
            .filter(|v| names::is_vnet(&v.id))
            .collect())
    }

    /// Stage a VNet in a Nephos zone. `false` when it already exists. A VNet
    /// that exists in another zone, or a VNI used by another VNet, is an error.
    pub async fn ensure_vnet(&self, spec: &VnetSpec) -> Result<bool> {
        spec.validate()?;
        let zones = self.all_zones().await?;
        let zone = zones.iter().find(|z| z.id == spec.zone).ok_or_else(|| {
            Error::Config(format!(
                "zone `{}` does not exist; create it first",
                spec.zone
            ))
        })?;
        check_evpn(zone)?;
        let vnets = self.all_vnets().await?;
        if let Some(v) = vnets.iter().find(|v| v.id == spec.id) {
            if v.zone != spec.zone || v.vni != Some(spec.vni) {
                return Err(Error::Config(format!(
                    "vnet `{}` exists in zone `{}` with VNI {:?}",
                    v.id, v.zone, v.vni
                )));
            }
            return Ok(false);
        }
        if let Some(other) = vnets.iter().find(|v| v.vni == Some(spec.vni)) {
            return Err(Error::Config(format!(
                "VNI {} is used by vnet `{}`",
                spec.vni, other.id
            )));
        }
        let mut form = Form::new();
        form.put("vnet", &spec.id)
            .put("zone", &spec.zone)
            .put("tag", spec.vni)
            .put_opt("alias", spec.alias.as_deref());
        self.send(
            Method::POST,
            &["cluster", "sdn", "vnets"],
            &[],
            form.as_slice(),
        )
        .await?;
        Ok(true)
    }

    /// Stage the removal of a Nephos VNet. `false` when it is already gone.
    /// Delete its subnets first.
    pub async fn delete_vnet(&self, id: &str) -> Result<bool> {
        names::owned_vnet(id)?;
        let Some(v) = self.all_vnets().await?.into_iter().find(|v| v.id == id) else {
            return Ok(false);
        };
        if !names::is_zone(&v.zone) {
            return Err(GuardViolation::NotOwned {
                kind: "vnet",
                id: id.to_owned(),
                why: format!("it sits in zone `{}`, which is not a Nephos zone", v.zone),
            }
            .into());
        }
        self.send(Method::DELETE, &["cluster", "sdn", "vnets", id], &[], &[])
            .await?;
        Ok(true)
    }

    // ---- subnets -----------------------------------------------------------

    /// Subnets of a Nephos VNet. The VNet is re-read first: it must exist and
    /// sit in a Nephos zone.
    pub async fn list_subnets(&self, vnet: &str) -> Result<Vec<Subnet>> {
        self.require_vnet(vnet).await?;
        self.subnets_of(vnet).await
    }

    async fn subnets_of(&self, vnet: &str) -> Result<Vec<Subnet>> {
        self.get(&["cluster", "sdn", "vnets", vnet, "subnets"], &[])
            .await
    }

    /// Stage a subnet in a Nephos VNet. `false` when it already exists.
    pub async fn ensure_subnet(&self, spec: &SubnetSpec) -> Result<bool> {
        spec.validate()?;
        self.require_vnet(&spec.vnet).await?;
        let existing = self.subnets_of(&spec.vnet).await?;
        if existing.iter().any(|s| s.cidr == spec.cidr) {
            return Ok(false);
        }
        let mut form = Form::new();
        form.put("type", "subnet")
            .put("subnet", &spec.cidr)
            .put("gateway", spec.gateway)
            .put("snat", flag(spec.snat));
        self.send(
            Method::POST,
            &["cluster", "sdn", "vnets", &spec.vnet, "subnets"],
            &[],
            form.as_slice(),
        )
        .await?;
        Ok(true)
    }

    /// Stage an in-place change of a subnet's SNAT flag in a Nephos VNet, so a
    /// subnet in use is not deleted and recreated. Only SNAT can change: the
    /// gateway and the CIDR are never sent. Repeating it is a no-op
    /// ([`SubnetUpdate::Unchanged`]); a missing subnet or VNet is
    /// [`SubnetUpdate::Missing`]. The caller applies the SDN afterwards.
    pub async fn update_subnet(&self, vnet: &str, cidr: &str, snat: bool) -> Result<SubnetUpdate> {
        names::owned_vnet(vnet)?;
        names::network(cidr)?;
        if self.find_owned_vnet(vnet).await?.is_none() {
            return Ok(SubnetUpdate::Missing);
        }
        let Some(found) = self
            .subnets_of(vnet)
            .await?
            .into_iter()
            .find(|s| s.cidr == cidr)
        else {
            return Ok(SubnetUpdate::Missing);
        };
        if found.snat == snat {
            return Ok(SubnetUpdate::Unchanged);
        }
        // the ID comes from Proxmox but ends up in a path: check it anyway
        names::name("subnet ID", &found.id)?;
        let mut form = Form::new();
        form.put("snat", flag(snat));
        self.send(
            Method::PUT,
            &["cluster", "sdn", "vnets", vnet, "subnets", &found.id],
            &[],
            form.as_slice(),
        )
        .await?;
        Ok(SubnetUpdate::Changed)
    }

    /// Stage the removal of a subnet of a Nephos VNet. `false` when it is gone.
    pub async fn delete_subnet(&self, vnet: &str, cidr: &str) -> Result<bool> {
        names::owned_vnet(vnet)?;
        names::network(cidr)?;
        // a VNet that is gone has no subnets (retry-safe); one in a foreign
        // zone is refused
        if self.find_owned_vnet(vnet).await?.is_none() {
            return Ok(false);
        }
        let Some(found) = self
            .subnets_of(vnet)
            .await?
            .into_iter()
            .find(|s| s.cidr == cidr)
        else {
            return Ok(false);
        };
        // the ID comes from Proxmox but ends up in a path: check it anyway
        names::name("subnet ID", &found.id)?;
        self.send(
            Method::DELETE,
            &["cluster", "sdn", "vnets", vnet, "subnets", &found.id],
            &[],
            &[],
        )
        .await?;
        Ok(true)
    }

    /// A Nephos VNet in a Nephos zone, re-read. `None` when it does not exist;
    /// a VNet in a foreign zone is refused.
    pub(crate) async fn find_owned_vnet(&self, vnet: &str) -> Result<Option<Vnet>> {
        names::owned_vnet(vnet)?;
        match self.all_vnets().await?.into_iter().find(|v| v.id == vnet) {
            Some(v) if names::is_zone(&v.zone) => Ok(Some(v)),
            Some(v) => Err(GuardViolation::NotOwned {
                kind: "vnet",
                id: vnet.to_owned(),
                why: format!("it sits in zone `{}`, which is not a Nephos zone", v.zone),
            }
            .into()),
            None => Ok(None),
        }
    }

    /// Like [`Self::find_owned_vnet`], but a missing VNet is an error.
    pub(crate) async fn require_vnet(&self, vnet: &str) -> Result<Vnet> {
        self.find_owned_vnet(vnet)
            .await?
            .ok_or_else(|| Error::Config(format!("vnet `{vnet}` does not exist")))
    }

    // ---- apply -------------------------------------------------------------

    /// `PUT /cluster/sdn`: make every staged change live on every node. The
    /// engine's single SDN applier calls this (AD-05); applying with nothing
    /// staged is harmless. Wait for the task with [`PveClient::wait_task`].
    pub async fn apply_sdn(&self) -> Result<Upid> {
        let data = self
            .send(Method::PUT, &["cluster", "sdn"], &[], &[])
            .await?;
        match data.as_str() {
            Some(s) => Upid::parse(s),
            None => Err(Error::Decode("expected a task ID (UPID)".into())),
        }
    }
}

fn check_evpn(z: &Zone) -> Result<()> {
    if z.kind == "evpn" {
        Ok(())
    } else {
        Err(GuardViolation::NotOwned {
            kind: "zone",
            id: z.id.clone(),
            why: format!(
                "it is a `{}` zone, Nephos only creates `evpn` zones",
                z.kind
            ),
        }
        .into())
    }
}
