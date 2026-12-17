//! Reconciles the node-owned IPv4 VPC firewall table through the host runner.

use std::fmt::Write as _;

use nephos_proto::{
    ConfigSection, DesiredHostConfig, FirewallAction, FirewallProtocol, VpcFirewallRule,
};

use crate::dataplane::{DataPlane, DataPlaneError};
use crate::host::{Host, RealHost, run_ok};

const TABLE: &str = "nephos_vpc";
const GUEST_BRIDGES: &str = "fwbr*";
const SECTION: ConfigSection = ConfigSection::VpcFirewalls;
const LIST: &[&str] = &["-y", "-p", "list", "table", "ip", TABLE];

pub struct VpcFirewallPlane<D, H = RealHost> {
    inner: D,
    host: H,
}

impl<D> VpcFirewallPlane<D> {
    pub fn new(inner: D) -> Self {
        Self {
            inner,
            host: RealHost,
        }
    }
}

impl<D: DataPlane, H: Host> DataPlane for VpcFirewallPlane<D, H> {
    fn current(
        &self,
        section: ConfigSection,
        config: &DesiredHostConfig,
    ) -> Result<Option<String>, DataPlaneError> {
        if section != SECTION {
            return self.inner.current(section, config);
        }
        let wanted = render(config)?;
        if wanted.is_empty() || self.matches_table(&wanted)? {
            return Ok(Some(wanted));
        }
        Ok(None)
    }

    fn apply(
        &self,
        section: ConfigSection,
        rendered: &str,
        config: &DesiredHostConfig,
    ) -> Result<(), DataPlaneError> {
        if section != SECTION {
            return self.inner.apply(section, rendered, config);
        }
        let table = render(config)?;
        if table.is_empty() {
            return Ok(());
        }
        let batch = format!("destroy table ip {TABLE}\n{table}");
        run_ok(&self.host, "nft", &["-f", "-"], Some(batch.as_bytes()))?;
        if !self.matches_table(&table)? {
            return Err(DataPlaneError::FirewallReadBack);
        }
        Ok(())
    }
}

impl<D, H: Host> VpcFirewallPlane<D, H> {
    fn matches_table(&self, wanted: &str) -> Result<bool, DataPlaneError> {
        let output = match run_ok(&self.host, "nft", LIST, None) {
            Ok(output) => output,
            Err(crate::host::HostError::Failed { ref stderr, .. })
                if stderr.contains("No such file or directory") =>
            {
                return Ok(false);
            }
            Err(error) => return Err(error.into()),
        };
        // The renderer uses nft's list syntax and numeric priorities and IP protocols. Ignore
        // indentation while comparing the entire table, including rule order.
        Ok(output
            .stdout
            .split_ascii_whitespace()
            .eq(wanted.split_ascii_whitespace()))
    }
}

pub fn render(config: &DesiredHostConfig) -> Result<String, DataPlaneError> {
    config.validate_vpc_firewalls()?;
    let Some(vpcs) = &config.vpc_firewalls else {
        return Ok(String::new());
    };
    let mut vpcs: Vec<_> = vpcs.iter().collect();
    vpcs.sort_unstable_by_key(|vpc| vpc.vpc_id);

    let mut table = format!("table ip {TABLE} {{\n");
    if !vpcs.is_empty() {
        // Separate hooks ensure that an outbound accept still meets the
        // destination VPC's inbound policy when both apply to one packet.
        for (direction, addr, priority) in [("out", "saddr", -10), ("in", "daddr", -9)] {
            let _ = writeln!(table, "    chain forward_{direction} {{");
            let _ = writeln!(
                table,
                "        type filter hook forward priority {priority}; policy accept;"
            );
            for vpc in &vpcs {
                let id = vpc.vpc_id.as_uuid().simple();
                let mut subnets = vpc.subnets.clone();
                subnets.sort_unstable();
                for subnet in subnets {
                    let _ = writeln!(
                        table,
                        "        ip {addr} {subnet}/24 jump vpc_{id}_{direction}"
                    );
                }
            }
            table.push_str("    }\n");
        }
    }
    for vpc in vpcs {
        let id = vpc.vpc_id.as_uuid().simple();
        for (direction, peer, rules) in [
            ("out", "daddr", &vpc.outbound),
            ("in", "saddr", &vpc.inbound),
        ] {
            let _ = writeln!(table, "    chain vpc_{id}_{direction} {{");
            table
                .push_str("        ct state established accept\n        ct state related accept\n");
            for rule in rules {
                render_rule(&mut table, peer, rule);
            }
            if direction == "in" {
                let mut interfaces = vpc.interfaces.clone();
                interfaces.sort_unstable();
                for interface in interfaces {
                    let _ = writeln!(
                        table,
                        "        iifname \"{interface}\" goto vpc_{id}_inside"
                    );
                }
                // A guest with the Proxmox firewall on sits behind its own `fwbr<vmid>i<n>`
                // bridge, which the panel cannot list. `inside` still drops foreign sources.
                let _ = writeln!(
                    table,
                    "        iifname \"{GUEST_BRIDGES}\" goto vpc_{id}_inside"
                );
                table.push_str("        drop\n");
            } else {
                table.push_str("        accept\n");
            }
            table.push_str("    }\n");
        }
        let _ = writeln!(table, "    chain vpc_{id}_inside {{");
        let mut subnets = vpc.subnets.clone();
        subnets.sort_unstable();
        for subnet in subnets {
            let _ = writeln!(table, "        ip saddr {subnet}/24 accept");
        }
        table.push_str("        drop\n    }\n");
    }
    table.push_str("}\n");
    Ok(table)
}

fn render_rule(table: &mut String, peer: &str, rule: &VpcFirewallRule) {
    table.push_str("        ");
    if let Some(cidr) = rule.peer_cidr {
        // Match nft's listing: /32 prints as a bare address. /0 matches all.
        match cidr.prefix_len() {
            0 => {}
            32 => {
                let _ = write!(table, "ip {peer} {} ", cidr.addr());
            }
            _ => {
                let _ = write!(table, "ip {peer} {} ", cidr.trunc());
            }
        }
    }
    let transport = match rule.protocol {
        FirewallProtocol::Tcp => "tcp",
        FirewallProtocol::Udp => "udp",
        _ => "",
    };
    if let Some((first, last)) = rule.port_range {
        let _ = write!(table, "{transport} dport {first}");
        if first != last {
            let _ = write!(table, "-{last}");
        }
        table.push(' ');
    } else {
        table.push_str(match rule.protocol {
            FirewallProtocol::Any => "",
            FirewallProtocol::Tcp => "ip protocol 6 ",
            FirewallProtocol::Udp => "ip protocol 17 ",
            FirewallProtocol::Icmp => "ip protocol 1 ",
        });
    }
    table.push_str(match rule.action {
        FirewallAction::Accept => "accept\n",
        FirewallAction::Drop => "drop\n",
        FirewallAction::Reject => "reject\n",
    });
}

#[cfg(test)]
mod tests;
