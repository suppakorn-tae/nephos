//! LXC network-leg configuration and validation.

use crate::error::{Error, Result};
use crate::guard::valid_name;

/// One network interface of a container being created. The gateway gets one
/// leg per subnet (NET-11).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LxcNet {
    /// Bridge on the node, e.g. `vmbr0`.
    pub bridge: String,
    /// Address with prefix (`10.10.40.2/24`), `dhcp`, or `manual`.
    pub ip: Option<String>,
    /// Default gateway for this leg.
    pub gateway: Option<String>,
    /// Fixed MAC address; Proxmox generates one when absent.
    pub hwaddr: Option<String>,
    /// MTU for this leg (AD-12 uses 1450 inside a VPC).
    pub mtu: Option<u16>,
    /// Enable the container firewall on this leg.
    pub firewall: bool,
}

impl LxcNet {
    /// A leg on `bridge` with no address yet.
    pub fn new(bridge: impl Into<String>) -> Self {
        Self {
            bridge: bridge.into(),
            ip: None,
            gateway: None,
            hwaddr: None,
            mtu: None,
            firewall: false,
        }
    }

    /// Set a static address (`cidr`) and optionally its gateway.
    pub fn address(mut self, cidr: impl Into<String>, gateway: impl Into<String>) -> Self {
        self.ip = Some(cidr.into());
        self.gateway = Some(gateway.into());
        self
    }

    /// Use DHCP for this leg.
    pub fn dhcp(mut self) -> Self {
        self.ip = Some("dhcp".into());
        self
    }

    /// Set a fixed MAC address.
    pub fn mac(mut self, hwaddr: impl Into<String>) -> Self {
        self.hwaddr = Some(hwaddr.into());
        self
    }

    /// Set the MTU.
    pub fn mtu(mut self, mtu: u16) -> Self {
        self.mtu = Some(mtu);
        self
    }

    /// Enable the firewall on this leg.
    pub fn firewall(mut self) -> Self {
        self.firewall = true;
        self
    }

    /// The `netN` value Proxmox stores.
    pub(super) fn config(&self, index: usize) -> Result<String> {
        if !valid_name(&self.bridge) {
            return Err(Error::Config(format!("invalid bridge `{}`", self.bridge)));
        }
        let mut parts = vec![
            format!("name=eth{index}"),
            format!("bridge={}", self.bridge),
        ];
        if let Some(ip) = &self.ip {
            if !valid_address(ip) {
                return Err(Error::Config(format!("invalid address `{ip}`")));
            }
            parts.push(format!("ip={ip}"));
        }
        if let Some(gateway) = &self.gateway {
            if !valid_address(gateway) || gateway.eq_ignore_ascii_case("dhcp") {
                return Err(Error::Config(format!("invalid gateway `{gateway}`")));
            }
            parts.push(format!("gw={gateway}"));
        }
        if let Some(mac) = &self.hwaddr {
            if !valid_mac(mac) {
                return Err(Error::Config(format!("invalid MAC address `{mac}`")));
            }
            parts.push(format!("hwaddr={mac}"));
        }
        if let Some(mtu) = self.mtu {
            if !(576..=65535).contains(&mtu) {
                return Err(Error::Config(format!("invalid MTU {mtu}")));
            }
            parts.push(format!("mtu={mtu}"));
        }
        if self.firewall {
            parts.push("firewall=1".into());
        }
        Ok(parts.join(","))
    }
}

/// A container address: `dhcp`, `manual`, or an IPv4/IPv6 address with prefix.
pub(super) fn valid_address(value: &str) -> bool {
    matches!(value, "dhcp" | "manual")
        || (!value.is_empty()
            && value.len() <= 64
            && value
                .chars()
                .all(|c| c.is_ascii_hexdigit() || matches!(c, '.' | ':' | '/')))
}

fn valid_mac(mac: &str) -> bool {
    let groups: Vec<&str> = mac.split(':').collect();
    groups.len() == 6
        && groups
            .iter()
            .all(|g| g.len() == 2 && g.bytes().all(|b| b.is_ascii_hexdigit()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nets_are_formatted_and_validated() {
        let net = LxcNet::new("vmbr0")
            .address("10.10.40.2/24", "10.10.40.1")
            .mac("AA:BB:CC:DD:EE:01")
            .mtu(1450)
            .firewall();
        assert_eq!(
            net.config(1).unwrap(),
            "name=eth1,bridge=vmbr0,ip=10.10.40.2/24,gw=10.10.40.1,hwaddr=AA:BB:CC:DD:EE:01,mtu=1450,firewall=1"
        );
        assert!(LxcNet::new("vmbr0").mac("nope").config(0).is_err());
        assert!(LxcNet::new("a/b").config(0).is_err());
        assert!(LxcNet::new("vmbr0").mtu(1).config(0).is_err());
    }
}
