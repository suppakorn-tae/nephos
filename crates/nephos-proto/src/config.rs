//! The desired host config: what the panel tells one exit node to apply (AD-03).
//!
//! The agent owns the translation into commands; this crate only says what the
//! desired state is. The config is **complete for the host**: a section that is
//! absent or empty is meant to be gone, so applying the same config twice gives
//! the same result (ARC-03) and removing a rule is just the next version of the
//! config. Both exit nodes get the same NAT and keepalived rules; only the VRRP
//! master holds the addresses, so a takeover is keepalived moving them (AD-03).
//!
//! Units: addresses are `std::net` values (no strings to re-parse), VRF ids are
//! the VPC's `vpcs.vrf_vni`, MTUs are bytes, intervals are seconds.

use std::net::{IpAddr, Ipv4Addr};

use nephos_core::ResourceId;
use serde::{Deserialize, Serialize};

use crate::error::{ProtocolError, Result};
use crate::version::{Compatibility, ProtocolVersion};

/// The MTU every VPC VM gets from its gateway's DHCP option 26 (AD-12), and
/// the MTU the VRF egress routes carry: VXLAN costs 50 bytes and the switch and
/// host keep their MTU (NET-04).
pub const VPC_MTU: u16 = 1450;

/// Smallest MTU a config may ask for: the IPv4 minimum an interface can carry.
pub const MTU_MIN: u16 = 576;
/// Largest MTU a config may ask for: jumbo frames, the most a Linux interface
/// can be expected to take. Anything above this is a typo, not intent.
pub const MTU_MAX: u16 = 9000;

/// Everything one exit node must apply, plus the revision it applies.
///
/// The panel bumps [`version`](Self::version) on every change; the agent applies
/// and reports the same number back, so the panel knows how far behind a host is
/// (`hosts.config_version` / `hosts.applied_version`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesiredHostConfig {
    /// Version of the protocol this message is written in.
    pub protocol_version: ProtocolVersion,
    /// The host this config is for (`hosts.id`).
    pub host_id: ResourceId,
    /// Monotonic desired revision for this host (`hosts.config_version`). The
    /// agent reports the highest one it applied as `applied_version`.
    pub version: u64,
    /// NAT for pseudo-public addresses and for VPC egress, in nftables terms.
    pub nat_rules: Vec<NatRule>,
    /// One default route per VPC VRF, out to the egress network (NET-04).
    pub vrf_routes: Vec<VrfEgressRoute>,
    /// VRRP instances holding the pseudo-public addresses (NET-12).
    pub keepalived_instances: Vec<KeepalivedInstance>,
    /// VPC gateway containers this host runs (NET-11).
    pub gateways: Vec<GatewayConfig>,
    /// Pseudo-public addresses to probe for conflicts before use (IP-06).
    pub arp_probes: Vec<ArpProbeTarget>,
}

impl DesiredHostConfig {
    /// Checks the invariants the docs state — non-empty identifiers and
    /// interfaces, VRRP numbers in range, `/24` subnets, unique reservations and
    /// VRRP ids — so a bad config fails at the sender, before an agent writes
    /// half of it with nftables. It is not a policy engine: it never decides
    /// what *should* be in the config.
    pub fn validate(&self) -> Result<()> {
        for rule in &self.nat_rules {
            rule.validate()?;
        }
        for route in &self.vrf_routes {
            route.validate()?;
        }

        let mut vrrp_ids = Vec::new();
        for instance in &self.keepalived_instances {
            instance.validate()?;
            // keepalived addresses one VRID per interface; a second instance with
            // the same pair would fail to start and take the whole group with it.
            let key = (instance.interface.as_str(), instance.virtual_router_id);
            if vrrp_ids.contains(&key) {
                return Err(ProtocolError::Duplicate {
                    what: "VRRP virtual router id on one interface",
                    value: format!("{} on {}", instance.virtual_router_id, instance.interface),
                });
            }
            vrrp_ids.push(key);
        }

        for gateway in &self.gateways {
            gateway.validate()?;
        }
        for probe in &self.arp_probes {
            probe.validate()?;
        }
        Ok(())
    }

    /// Applies rule 3 of the compatibility rule: an agent may only apply a config
    /// whose protocol version it implements (same major, minor not newer). Use
    /// this right after decoding a config, before touching the host.
    ///
    /// Returns the [`Compatibility`] when the config may be applied
    /// ([`Exact`](Compatibility::Exact) or [`PeerOlder`](Compatibility::PeerOlder)).
    /// A config from a newer minor decodes (rule 2) but is refused here: the
    /// agent answers with an [`AgentReport`](crate::AgentReport) whose `outcome`
    /// is [`Rejected`](crate::ApplyOutcome::Rejected), `refused_version` is this
    /// config's [`version`](Self::version), and a
    /// [`ConfigSection::Protocol`](crate::ConfigSection::Protocol) error naming
    /// both versions. See the deployment note in the crate docs: a panel must
    /// keep writing the old minor until the agents are upgraded.
    pub fn check_supported_by(&self, supported: ProtocolVersion) -> Result<Compatibility> {
        let compatibility = supported.accepts(self.protocol_version)?;
        if compatibility.peer_is_newer() {
            return Err(ProtocolError::UnsupportedVersion {
                needed: self.protocol_version,
                supported,
            });
        }
        Ok(compatibility)
    }
}

/// One NAT rule, in the two shapes the data plane needs.
///
/// One rule per pseudo-public address (IP-03) and one per NAT-ing subnet
/// (NET-07); both exit nodes receive the same list (AD-03).
///
/// Hairpin is not a per-rule choice: IP-07 makes traffic from inside a VPC
/// hairpin on the exit node for *every* pseudo-public address, so the agent
/// derives those rules instead of receiving a switch for them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum NatRule {
    /// A 1:1 mapping between a pseudo-public address and a VM address inside a
    /// VPC, crossing the VRF boundary (IP-03).
    OneToOne(OneToOneNat),
    /// Rewrites one VPC subnet's source address to the egress network's address
    /// (NET-04). A subnet without one of these is private (NET-07).
    EgressSnat(EgressSnat),
}

impl NatRule {
    /// Checks the rule's identifiers, interface name and addresses.
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::OneToOne(rule) => rule.validate(),
            Self::EgressSnat(rule) => rule.validate(),
        }
    }
}

/// A 1:1 address mapping, e.g. `10.10.40.101` ⇄ a VM's `172.16.7.5` (IP-03).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OneToOneNat {
    /// The pseudo-public address row (`pseudo_public_ips.id`), so the agent can
    /// report an error against the exact rule.
    pub ip_id: ResourceId,
    /// The VM the address is attached to (`pseudo_public_ips.vm_id`).
    pub vm_id: ResourceId,
    /// The VPC the private address lives in (`vpcs.id`).
    pub vpc_id: ResourceId,
    /// The pseudo-public address itself; always a single host address (IP-02).
    pub public_address: Ipv4Addr,
    /// The VM's address inside the VPC (`172.16.n.x`), reached through the VRF.
    pub private_address: Ipv4Addr,
    /// Routing table id of the VPC's VRF (`vpcs.vrf_vni`, NET-01). The NAT
    /// crosses that VRF boundary, so the per-VRF conntrack zone matters (R-01).
    pub vrf_id: u32,
    /// The interface carrying the pool's VLAN, e.g. `vmbr0.40`. Per rule because
    /// more than one pool may exist on different VLANs (IP-05).
    pub public_interface: String,
}

impl OneToOneNat {
    fn validate(&self) -> Result<()> {
        require_non_empty("public_interface", &self.public_interface)?;
        require_vrf_id(self.vrf_id)?;
        Ok(())
    }
}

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
    /// The address on the egress network that the subnet's traffic is rewritten
    /// to; IPv4 today, IPv6 when the egress network is dual stack.
    pub source_address: IpAddr,
    /// The egress interface, e.g. `vmbr0.98`.
    pub egress_interface: String,
}

impl EgressSnat {
    fn validate(&self) -> Result<()> {
        require_vrf_id(self.vrf_id)?;
        require_subnet("subnet", self.subnet)?;
        require_non_empty("egress_interface", &self.egress_interface)?;
        Ok(())
    }
}

/// The default route inside one VPC's VRF, out to the egress network (NET-04):
/// VMs leave through an exit node with SNAT and no route is needed back (NET-13).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VrfEgressRoute {
    /// The VPC whose VRF this is (`vpcs.id`).
    pub vpc_id: ResourceId,
    /// Routing table id of the VPC's VRF (`vpcs.vrf_vni`, NET-01).
    pub vrf_id: u32,
    /// The default next hop on the egress network.
    pub default_via: IpAddr,
    /// The source address for traffic leaving the VRF, so the router sees a
    /// stable address per VPC.
    pub source_address: IpAddr,
    /// The egress interface, e.g. `vmbr0.98`.
    pub egress_interface: String,
    /// MTU for the VRF's routes: [`VPC_MTU`] in phase 1 (AD-12). VXLAN's 50 bytes
    /// are absorbed by the VM's own MTU, so the switch and host MTU stay as they
    /// are (R-04).
    pub mtu: u16,
}

impl VrfEgressRoute {
    fn validate(&self) -> Result<()> {
        require_vrf_id(self.vrf_id)?;
        require_non_empty("egress_interface", &self.egress_interface)?;
        require_mtu(self.mtu)?;
        Ok(())
    }
}

/// One keepalived VRRP instance (NET-12).
///
/// Every exit node gets the same instances and addresses; only the master holds
/// the addresses, so a takeover is keepalived moving them and nothing else
/// (AD-03). The difference between the nodes is [`priority`](Self::priority),
/// which comes from `hosts.exit_priority`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeepalivedInstance {
    /// Instance name, unique on the host; keepalived's `vrrp_instance` label.
    pub name: String,
    /// VRRP virtual router id, 1–255, unique per interface.
    pub virtual_router_id: u8,
    /// VRRP priority, 1–255: the higher value holds the addresses. Keepalived
    /// compares it between the two exit nodes only.
    pub priority: u8,
    /// Interface carrying the virtual addresses, e.g. `vmbr0.40` (the pool's VLAN).
    pub interface: String,
    /// Addresses the master holds; the pseudo-public addresses, one per attached
    /// IP. Must not be empty: an instance with nothing to advertise is a mistake.
    pub virtual_addresses: Vec<Ipv4Addr>,
}

impl KeepalivedInstance {
    fn validate(&self) -> Result<()> {
        require_non_empty("name", &self.name)?;
        require_non_empty("interface", &self.interface)?;
        require_range(
            "virtual_router_id",
            i64::from(self.virtual_router_id),
            1,
            255,
        )?;
        require_range("priority", i64::from(self.priority), 1, 255)?;
        if self.virtual_addresses.is_empty() {
            return Err(ProtocolError::Empty {
                field: "virtual_addresses",
            });
        }
        Ok(())
    }
}

/// The config of one VPC gateway container: the DHCP/DNS the agent writes into
/// its dnsmasq (AD-06, NET-11).
///
/// The gateway holds no state — it is rebuilt from the database — so this is the
/// whole config, not a delta. Phase 1 needs reservations and DNS; the tunnel and
/// tailscale pieces are phase 2 and are deliberately absent until then.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GatewayConfig {
    /// The gateway row (`vpc_gateways.id`).
    pub gateway_id: ResourceId,
    /// The VPC it belongs to (`vpc_gateways.vpc_id`).
    pub vpc_id: ResourceId,
    /// The gateway LXC's VMID (`vpc_gateways.ct_vmid`).
    pub ct_vmid: u32,
    /// The DNS domain dnsmasq answers for: `<vpc>.internal` (ARC-09), so a VM is
    /// `<hostname>.<vpc>.internal`.
    pub dns_domain: String,
    /// MTU handed to VMs by DHCP option 26: [`VPC_MTU`] (AD-06, AD-12).
    pub dhcp_mtu: u16,
    /// Static reservations and nothing else: there is no dynamic range (AD-06).
    pub reservations: Vec<DhcpReservation>,
}

impl GatewayConfig {
    fn validate(&self) -> Result<()> {
        require_non_empty("dns_domain", &self.dns_domain)?;
        require_range("ct_vmid", i64::from(self.ct_vmid), 1, i64::from(u32::MAX))?;
        require_mtu(self.dhcp_mtu)?;

        // dnsmasq refuses to start on a duplicate address or MAC, and the
        // gateway is rebuilt from this list, so catch it before the agent
        // writes the file.
        let mut addresses: Vec<String> = Vec::new();
        let mut macs: Vec<String> = Vec::new();
        for reservation in &self.reservations {
            reservation.validate()?;

            let address = reservation.address.to_string();
            if addresses.contains(&address) {
                return Err(ProtocolError::Duplicate {
                    what: "DHCP reservation address",
                    value: address,
                });
            }
            addresses.push(address);

            let mac = reservation.mac_address.to_lowercase();
            if macs.contains(&mac) {
                return Err(ProtocolError::Duplicate {
                    what: "DHCP reservation MAC",
                    value: mac,
                });
            }
            macs.push(mac);
        }
        Ok(())
    }
}

/// One DHCP reservation: a MAC address and the address it always gets (AD-06).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DhcpReservation {
    /// The VM the reservation is for (`virtual_machines.id`), for error reporting.
    pub vm_id: ResourceId,
    /// The NIC's MAC address, six hex groups `aa:bb:cc:dd:ee:ff`. A string
    /// because `std` has no MAC type and the docs only need dnsmasq's textual
    /// form; it is compared case-insensitively and written lower-case.
    pub mac_address: String,
    /// The address the VM gets (NET-03); inside the VPC's subnet.
    pub address: Ipv4Addr,
    /// The name in `<hostname>.<vpc>.internal` (ARC-09).
    pub hostname: String,
}

impl DhcpReservation {
    fn validate(&self) -> Result<()> {
        require_non_empty("hostname", &self.hostname)?;
        require_mac(&self.mac_address)?;
        Ok(())
    }
}

/// One address to probe with ARP before handing it out (IP-06): if anything
/// answers, the address is a conflict and must not be used.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArpProbeTarget {
    /// The pseudo-public address row (`pseudo_public_ips.id`), so the result can
    /// be attached to the right resource.
    pub ip_id: ResourceId,
    /// The address to probe.
    pub address: Ipv4Addr,
    /// The interface in the pool's subnet to probe on, e.g. `vmbr0.40`.
    pub interface: String,
    /// Seconds between probes while the address is attached. The agent probes
    /// until it reports a result; it never uses an unanswered address without a
    /// conflict-free probe (IP-06).
    pub interval_seconds: u32,
}

impl ArpProbeTarget {
    fn validate(&self) -> Result<()> {
        require_non_empty("interface", &self.interface)?;
        require_range(
            "interval_seconds",
            i64::from(self.interval_seconds),
            1,
            i64::from(u32::MAX),
        )?;
        Ok(())
    }
}

/// A VRF id must be a usable routing table id (`vpcs.vrf_vni` cannot be zero).
fn require_vrf_id(vrf_id: u32) -> Result<()> {
    require_range("vrf_id", i64::from(vrf_id), 1, 16_777_215)
}

/// An MTU must be plausible for a Linux interface.
fn require_mtu(mtu: u16) -> Result<()> {
    require_range(
        "mtu",
        i64::from(mtu),
        i64::from(MTU_MIN),
        i64::from(MTU_MAX),
    )
}

/// Subnets are whole `/24`s taken from the VPC range (NET-02).
fn require_subnet(field: &'static str, address: Ipv4Addr) -> Result<()> {
    if address.octets()[3] != 0 || address.is_unspecified() {
        return Err(ProtocolError::NotSubnet {
            field,
            value: address,
        });
    }
    Ok(())
}

fn require_non_empty(field: &'static str, value: &str) -> Result<()> {
    if value.trim().is_empty() {
        return Err(ProtocolError::Empty { field });
    }
    Ok(())
}

fn require_range(field: &'static str, value: i64, min: i64, max: i64) -> Result<()> {
    if !(min..=max).contains(&value) {
        return Err(ProtocolError::OutOfRange {
            field,
            value,
            min,
            max,
        });
    }
    Ok(())
}

/// A MAC address as dnsmasq takes it: six two-digit hex groups, `:` separated,
/// case-insensitive (it is written lower-case).
fn require_mac(value: &str) -> Result<()> {
    let groups: Vec<&str> = value.split(':').collect();
    let shaped = groups.len() == 6
        && groups
            .iter()
            .all(|group| group.len() == 2 && group.bytes().all(|byte| byte.is_ascii_hexdigit()));
    if !shaped {
        return Err(ProtocolError::Invalid {
            field: "mac_address",
            value: value.to_owned(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::version::PROTOCOL_VERSION;

    /// A deterministic UUID for fixtures; the version bits do not matter to the
    /// wire format (it is only ever a string).
    fn id(n: u128) -> ResourceId {
        format!("01936f8a-0000-7000-8000-{n:012}")
            .parse()
            .expect("fixture UUID")
    }

    fn one_to_one() -> OneToOneNat {
        OneToOneNat {
            ip_id: id(1),
            vm_id: id(2),
            vpc_id: id(3),
            public_address: Ipv4Addr::new(10, 10, 40, 101),
            private_address: Ipv4Addr::new(172, 16, 7, 5),
            vrf_id: 7,
            public_interface: "vmbr0.40".to_owned(),
        }
    }

    fn keepalived(interface: &str, virtual_router_id: u8) -> KeepalivedInstance {
        KeepalivedInstance {
            name: "vrrp-pool".to_owned(),
            virtual_router_id,
            priority: 100,
            interface: interface.to_owned(),
            virtual_addresses: vec![Ipv4Addr::new(10, 10, 40, 101)],
        }
    }

    #[test]
    fn nat_rule_validation() {
        assert!(NatRule::OneToOne(one_to_one()).validate().is_ok());

        let mut rule = one_to_one();
        rule.public_interface.clear();
        assert!(matches!(
            NatRule::OneToOne(rule).validate(),
            Err(ProtocolError::Empty {
                field: "public_interface"
            })
        ));

        let mut rule = one_to_one();
        rule.vrf_id = 0;
        assert!(matches!(
            NatRule::OneToOne(rule).validate(),
            Err(ProtocolError::OutOfRange {
                field: "vrf_id",
                ..
            })
        ));
    }

    #[test]
    fn egress_snat_requires_a_slash_24_subnet() {
        let rule = EgressSnat {
            vpc_id: id(3),
            subnet_id: id(4),
            subnet: Ipv4Addr::new(172, 16, 7, 5),
            vrf_id: 7,
            source_address: IpAddr::V4(Ipv4Addr::new(10, 10, 40, 1)),
            egress_interface: "vmbr0.98".to_owned(),
        };
        assert!(matches!(
            rule.validate(),
            Err(ProtocolError::NotSubnet {
                field: "subnet",
                ..
            })
        ));
    }

    #[test]
    fn keepalived_ranges_and_unique_vrid_per_interface() {
        assert!(keepalived("vmbr0.40", 51).validate().is_ok());

        let mut instance = keepalived("vmbr0.40", 51);
        instance.priority = 0;
        assert!(matches!(
            instance.validate(),
            Err(ProtocolError::OutOfRange {
                field: "priority",
                ..
            })
        ));

        let mut instance = keepalived("vmbr0.40", 51);
        instance.virtual_router_id = 0;
        assert!(matches!(
            instance.validate(),
            Err(ProtocolError::OutOfRange {
                field: "virtual_router_id",
                ..
            })
        ));

        let mut instance = keepalived("vmbr0.40", 51);
        instance.virtual_addresses.clear();
        assert!(matches!(
            instance.validate(),
            Err(ProtocolError::Empty {
                field: "virtual_addresses"
            })
        ));
    }

    #[test]
    fn duplicate_vrid_on_one_interface_is_refused() {
        let config =
            config_with_keepalived(vec![keepalived("vmbr0.40", 51), keepalived("vmbr0.40", 51)]);
        assert!(matches!(
            config.validate(),
            Err(ProtocolError::Duplicate { .. })
        ));

        // The same id on another interface is fine: VRIDs are per interface.
        let config =
            config_with_keepalived(vec![keepalived("vmbr0.40", 51), keepalived("vmbr0.50", 51)]);
        assert!(config.validate().is_ok());
    }

    #[test]
    fn dhcp_reservations_must_not_repeat() {
        let gateway = GatewayConfig {
            gateway_id: id(5),
            vpc_id: id(3),
            ct_vmid: 10_500,
            dns_domain: "example.internal".to_owned(),
            dhcp_mtu: VPC_MTU,
            reservations: vec![reservation(
                "aa:bb:cc:dd:ee:ff",
                Ipv4Addr::new(172, 16, 7, 10),
            )],
        };
        assert!(gateway.validate().is_ok());

        let mut crowded = gateway.clone();
        crowded.reservations.push(reservation(
            "aa:bb:cc:dd:ee:01",
            Ipv4Addr::new(172, 16, 7, 10),
        ));
        assert!(matches!(
            crowded.validate(),
            Err(ProtocolError::Duplicate {
                what: "DHCP reservation address",
                ..
            })
        ));

        let mut crowded = gateway.clone();
        crowded.reservations.push(reservation(
            "AA:BB:CC:DD:EE:FF",
            Ipv4Addr::new(172, 16, 7, 11),
        ));
        assert!(matches!(
            crowded.validate(),
            Err(ProtocolError::Duplicate {
                what: "DHCP reservation MAC",
                ..
            })
        ));
    }

    #[test]
    fn mac_and_mtu_and_interval_are_checked() {
        let mut gateway = GatewayConfig {
            gateway_id: id(5),
            vpc_id: id(3),
            ct_vmid: 10_500,
            dns_domain: "example.internal".to_owned(),
            dhcp_mtu: 0,
            reservations: Vec::new(),
        };
        assert!(matches!(
            gateway.validate(),
            Err(ProtocolError::OutOfRange { field: "mtu", .. })
        ));
        gateway.dhcp_mtu = VPC_MTU;

        gateway
            .reservations
            .push(reservation("not-a-mac", Ipv4Addr::new(172, 16, 7, 10)));
        assert!(matches!(
            gateway.validate(),
            Err(ProtocolError::Invalid {
                field: "mac_address",
                ..
            })
        ));

        let probe = ArpProbeTarget {
            ip_id: id(1),
            address: Ipv4Addr::new(10, 10, 40, 101),
            interface: String::new(),
            interval_seconds: 0,
        };
        assert!(matches!(probe.validate(), Err(ProtocolError::Empty { .. })));
    }

    #[test]
    fn the_agent_refuses_a_config_that_asks_for_a_newer_minor() {
        let mut config = config_with_keepalived(Vec::new());
        config.protocol_version = ProtocolVersion::new(1, 2);

        assert!(matches!(
            config.check_supported_by(PROTOCOL_VERSION),
            Err(ProtocolError::UnsupportedVersion { .. })
        ));
        // Same version, or a newer agent, is fine, and says how compatible it is.
        assert_eq!(
            config.check_supported_by(ProtocolVersion::new(1, 2)),
            Ok(Compatibility::Exact)
        );
        assert_eq!(
            config.check_supported_by(ProtocolVersion::new(1, 3)),
            Ok(Compatibility::PeerOlder)
        );
        // An agent older than the config refuses it.
        assert!(matches!(
            config.check_supported_by(ProtocolVersion::new(1, 1)),
            Err(ProtocolError::UnsupportedVersion { .. })
        ));
        // A different major is never interpreted.
        assert!(matches!(
            config.check_supported_by(ProtocolVersion::new(2, 0)),
            Err(ProtocolError::MajorMismatch { .. })
        ));
    }

    fn reservation(mac: &str, address: Ipv4Addr) -> DhcpReservation {
        DhcpReservation {
            vm_id: id(6),
            mac_address: mac.to_owned(),
            address,
            hostname: "web-1".to_owned(),
        }
    }

    fn config_with_keepalived(instances: Vec<KeepalivedInstance>) -> DesiredHostConfig {
        DesiredHostConfig {
            protocol_version: PROTOCOL_VERSION,
            host_id: id(7),
            version: 3,
            nat_rules: Vec::new(),
            vrf_routes: Vec::new(),
            keepalived_instances: instances,
            gateways: Vec::new(),
            arp_probes: Vec::new(),
        }
    }
}
