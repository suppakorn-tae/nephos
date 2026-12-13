//! Wire representation and validation of subnet SNAT rules.

use std::net::{IpAddr, Ipv4Addr};

use nephos_core::ResourceId;
use serde::{Deserialize, Deserializer, Serialize};

use super::{require_non_empty, require_subnet, require_vrf_id};
use crate::error::{ProtocolError, Result};

/// SNAT for one VPC subnet leaving through the egress network (NET-04, NET-07).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EgressSnat {
    /// The VPC the subnet belongs to (`vpcs.id`).
    pub vpc_id: ResourceId,
    /// The subnet that gets internet access (`subnets.id`); per subnet, because
    /// a subnet without SNAT is private (NET-07).
    pub subnet_id: ResourceId,
    /// The subnet's network address (`subnets.cidr`). Subnets are always `/24`
    /// (NET-02), so the prefix length is not sent.
    pub subnet: Ipv4Addr,
    /// Routing table id of the VPC's VRF (`vpcs.vrf_vni`).
    pub vrf_id: u32,
    /// The VRF's network device name, e.g. `vrf_labz`: what the egress guard's
    /// `iifname` rule matches on, which `vrf_id` (the routing table id) cannot
    /// yield. Optional on the wire — a panel that does not send it decodes as
    /// `""`.
    #[serde(default, deserialize_with = "deserialize_vrf_device")]
    pub vrf_device: String,
    /// The address on the egress network that the subnet's traffic is rewritten
    /// to; IPv4 today, IPv6 when the egress network is dual stack.
    pub source_address: IpAddr,
    /// The egress interface, e.g. `vmbr0.98`.
    pub egress_interface: String,
}

impl EgressSnat {
    pub(super) fn validate(&self) -> Result<()> {
        validate_vrf_device(&self.vrf_device)?;
        require_vrf_id(self.vrf_id)?;
        require_subnet("subnet", self.subnet)?;
        require_non_empty("egress_interface", &self.egress_interface)?;
        Ok(())
    }
}

fn deserialize_vrf_device<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<String, D::Error> {
    let name = String::deserialize(deserializer)?;
    validate_vrf_device(&name).map_err(serde::de::Error::custom)?;
    Ok(name)
}

fn validate_vrf_device(name: &str) -> Result<()> {
    // Earlier snapshots may omit the device and opt out of VRF-specific policy.
    if name.is_empty()
        || (name.len() <= 15
            && !name.starts_with('-')
            && !matches!(name, "." | "..")
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte)))
    {
        return Ok(());
    }
    Err(ProtocolError::Invalid {
        field: "vrf_device",
        value: name.to_owned(),
    })
}
