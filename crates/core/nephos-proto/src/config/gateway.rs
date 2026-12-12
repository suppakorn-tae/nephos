//! Gateway configuration and validation.

use super::*;
use crate::tunnel::TunnelConfig;

/// The config of one VPC gateway container: the DHCP/DNS the agent writes into
/// its dnsmasq (AD-06, NET-11).
///
/// The gateway holds no state — it is rebuilt from the database — so this is the
/// whole config, not a delta.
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
    /// Cloudflare tunnel credentials for this VPC, when provisioned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tunnel: Option<TunnelConfig>,
    /// Tailscale subnet router settings, when enabled for this VPC.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tailscale: Option<crate::TailscaleConfig>,
}

impl GatewayConfig {
    pub(super) fn validate(&self) -> Result<()> {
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
