//! Desired VPC firewall policy and validation shared by the panel and node.

use std::collections::BTreeSet;

use ipnet::Ipv4Net;

use super::*;

use crate::version::VPC_FIREWALL_VERSION;

/// Policy for one VPC on a host that forwards its traffic.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VpcFirewall {
    /// The VPC's resource ID.
    pub vpc_id: ResourceId,
    /// The /24 network addresses allocated to the VPC.
    pub subnets: Vec<Ipv4Addr>,
    /// The VPC's SDN VRF and VNet interface names on this host.
    pub interfaces: Vec<String>,
    /// Inbound rules in ascending storage position.
    pub inbound: Vec<VpcFirewallRule>,
    /// Outbound rules in ascending storage position.
    pub outbound: Vec<VpcFirewallRule>,
}

/// A stored rule's enforcement fields. Comments stay in the panel.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VpcFirewallRule {
    /// Verdict for the first matching rule.
    pub action: FirewallAction,
    /// IPv4 protocol to match.
    pub protocol: FirewallProtocol,
    /// Source prefix for inbound rules or destination prefix for outbound rules.
    pub peer_cidr: Option<Ipv4Net>,
    /// Inclusive destination port range for TCP or UDP.
    pub port_range: Option<(u16, u16)>,
}

/// Stored firewall verdict.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FirewallAction {
    /// Permit the packet at this hook.
    Accept,
    /// Silently drop the packet.
    Drop,
    /// Drop the packet and send an ICMP error.
    Reject,
}

/// Stored IP protocol selector.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FirewallProtocol {
    /// Any IPv4 protocol.
    Any,
    /// TCP.
    Tcp,
    /// UDP.
    Udp,
    /// IPv4 ICMP.
    Icmp,
}

impl DesiredHostConfig {
    /// Refuse a snapshot that cannot be rendered without weakening its policy.
    pub fn validate_vpc_firewalls(&self) -> Result<()> {
        let legacy = VPC_FIREWALL_VERSION.is_newer_than(self.protocol_version);
        let vpcs = match (&self.vpc_firewalls, legacy) {
            (None, true) => return Ok(()),
            (None, false) => {
                return Err(ProtocolError::Inconsistent(
                    "protocol 1.1 or later requires a vpc_firewalls array",
                ));
            }
            (Some(_), true) => {
                return Err(ProtocolError::Inconsistent(
                    "vpc_firewalls requires protocol 1.1 or later",
                ));
            }
            (Some(vpcs), false) => vpcs,
        };

        let mut ids = BTreeSet::new();
        let mut subnets = BTreeSet::new();
        let mut interfaces = BTreeSet::new();
        for vpc in vpcs {
            if !ids.insert(vpc.vpc_id) {
                return Err(duplicate("firewall VPC", vpc.vpc_id));
            }
            if vpc.subnets.is_empty() || vpc.interfaces.is_empty() {
                return Err(ProtocolError::Inconsistent(
                    "a firewall VPC requires subnets and interfaces",
                ));
            }
            for &subnet in &vpc.subnets {
                require_subnet("vpc_firewalls.subnets", subnet)?;
                if !subnets.insert(subnet) {
                    return Err(duplicate("firewall subnet", subnet));
                }
            }
            for name in &vpc.interfaces {
                if name.is_empty()
                    || name.len() > 15
                    || matches!(name.as_str(), "." | "..")
                    || !name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
                {
                    return Err(ProtocolError::Invalid {
                        field: "vpc_firewalls.interfaces",
                        value: name.clone(),
                    });
                }
                if !interfaces.insert(name) {
                    return Err(duplicate("firewall interface", name));
                }
            }
            for rules in [&vpc.inbound, &vpc.outbound] {
                if rules.len() > 100 {
                    return Err(ProtocolError::Inconsistent(
                        "at most 100 rules per direction",
                    ));
                }
                for rule in rules {
                    if let Some((first, last)) = rule.port_range
                        && (first == 0
                            || first > last
                            || !matches!(
                                rule.protocol,
                                FirewallProtocol::Tcp | FirewallProtocol::Udp
                            ))
                    {
                        return Err(ProtocolError::Inconsistent(
                            "firewall port range requires TCP or UDP and ascending nonzero ports",
                        ));
                    }
                }
            }
        }
        Ok(())
    }
}

fn duplicate(what: &'static str, value: impl ToString) -> ProtocolError {
    ProtocolError::Duplicate {
        what,
        value: value.to_string(),
    }
}
