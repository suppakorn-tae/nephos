//! The agent's report: the facts the panel cannot get from Proxmox (AD-03).
//!
//! The agent pushes this after every reconcile (and on a schedule, so a silent
//! agent is visible). It is a fact, not a request: the panel accepts a report
//! whose minor is newer than it implements and ignores what it does not know
//! (compatibility rule 3, see the crate docs).
//!
//! The facts are the ones the architecture lists: the applied config version,
//! keepalived state (MASTER/BACKUP), ARP-probe results for pseudo-public
//! addresses (IP-06) and gateway health. No timestamps travel: the panel stamps
//! receipt itself (AD-11), so a retried or delayed report cannot claim to be old.

use std::net::Ipv4Addr;

use nephos_core::ResourceId;
use serde::{Deserialize, Serialize};

use crate::error::{ProtocolError, Result};
use crate::version::{Compatibility, ProtocolVersion};

/// What the agent did with the last [`DesiredHostConfig`](crate::DesiredHostConfig).
///
/// `PartiallyApplied` exists because the sections are independent: a gateway
/// file can fail while NAT is already in place, and the panel must show both.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApplyOutcome {
    /// Every section of the config is in place.
    Applied,
    /// Some sections are in place; the rest are listed in
    /// [`messages`](AgentReport::messages) as errors.
    PartiallyApplied,
    /// Nothing was applied: the agent refused the config outright (a protocol
    /// version it does not implement, or a config it could not decode). The
    /// previous config stays in place.
    Rejected,
    /// Something this build does not know reported: a newer agent added an
    /// outcome in a minor bump (rule 2). Receive-only — never written by a
    /// conforming sender; the rest of the report is still usable.
    #[serde(other)]
    Unknown,
}

/// Which part of the config an [`ApplyMessage`] is about, so the panel can point
/// at the right resource (UX-03: errors say what to do next).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfigSection {
    /// The message itself: version refusal, undecodable body.
    Protocol,
    /// [`nat_rules`](crate::DesiredHostConfig::nat_rules).
    NatRules,
    /// [`vrf_routes`](crate::DesiredHostConfig::vrf_routes).
    VrfRoutes,
    /// [`keepalived_instances`](crate::DesiredHostConfig::keepalived_instances).
    Keepalived,
    /// [`gateways`](crate::DesiredHostConfig::gateways).
    Gateways,
    /// [`arp_probes`](crate::DesiredHostConfig::arp_probes).
    ArpProbes,
    /// [`vpc_firewalls`](crate::DesiredHostConfig::vpc_firewalls).
    VpcFirewalls,
    /// [`addon_snippets`](crate::DesiredHostConfig::addon_snippets).
    AddonSnippets,
    /// A section a newer agent added in a minor bump (rule 2). Receive-only;
    /// the message text is kept.
    #[serde(other)]
    Unknown,
}

/// How bad an [`ApplyMessage`] is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    /// That part of the config is not in place.
    Error,
    /// That part is in place, but something is off (e.g. a probe answering late).
    Warning,
    /// A level a newer agent added in a minor bump (rule 2). Receive-only; treat
    /// it as a warning and keep the text.
    #[serde(other)]
    Unknown,
}

/// One error or warning from the last reconcile, tied to its section and, when
/// it is about one resource, to that resource.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApplyMessage {
    /// The section the message is about.
    pub section: ConfigSection,
    /// Whether that section is in place.
    pub severity: Severity,
    /// The resource within the section, when the message is about one: a NAT
    /// rule's address, a gateway (`vpcs.id`-scoped), an ARP target.
    pub resource_id: Option<ResourceId>,
    /// One sentence for the dashboard, e.g. `nftables rejected rule: ...`.
    pub message: String,
}

/// keepalived's state for one VRRP instance (`hosts.vrrp_state`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeepalivedState {
    /// The instance name, matching
    /// [`KeepalivedInstance::name`](crate::KeepalivedInstance::name).
    pub instance: String,
    /// MASTER, BACKUP or FAULT.
    pub state: VrrpState,
    /// The virtual addresses this node currently holds; empty on a backup, and
    /// only the master counts for `pseudo_public_ips` being ready (AD-03).
    pub held_addresses: Vec<Ipv4Addr>,
}

/// A keepalived instance state; the same three values as `hosts.vrrp_state`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum VrrpState {
    /// This node holds the virtual addresses.
    Master,
    /// The other exit node holds them.
    Backup,
    /// keepalived cannot see a peer; neither node is a trustworthy master.
    Fault,
    /// A state a newer agent added in a minor bump (rule 2), e.g. `INIT`.
    /// Receive-only: the instance name and held addresses are still usable.
    #[serde(other)]
    Unknown,
}

/// The result of probing one pseudo-public address (IP-06).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArpProbeResult {
    /// The pseudo-public address row (`pseudo_public_ips.id`).
    pub ip_id: ResourceId,
    /// The address that was probed.
    pub address: Ipv4Addr,
    /// The interface the probe went out on, matching
    /// [`ArpProbeTarget::interface`](crate::ArpProbeTarget::interface).
    pub interface: String,
    /// True when something answered: the address is in use and must not be
    /// handed out (`pseudo_public_ips.conflict`).
    pub conflict: bool,
    /// The MAC address that answered, when one did — enough for an admin to
    /// find the device.
    pub answered_by: Option<String>,
}

/// Health of one VPC gateway container on this host (NET-11).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GatewayHealth {
    /// The gateway row (`vpc_gateways.id`).
    pub gateway_id: ResourceId,
    /// The VPC it belongs to (`vpc_gateways.vpc_id`).
    pub vpc_id: ResourceId,
    /// True when the container runs and its services answer. The gateway holds
    /// no state, so an unhealthy one is rebuilt, not repaired (NET-11).
    pub healthy: bool,
    /// What is wrong when it is not, e.g. `dnsmasq not answering on eth0`.
    pub detail: Option<String>,
}

/// Everything the agent tells the panel after a reconcile (AD-03).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentReport {
    /// Version of the protocol this message is written in.
    pub protocol_version: ProtocolVersion,
    /// The host reporting (`hosts.id`).
    pub host_id: ResourceId,
    /// The agent's build version, for troubleshooting a host that misbehaves.
    pub agent_version: String,
    /// The highest config revision applied and still in effect
    /// (`hosts.applied_version`); `0` means nothing has been applied yet.
    pub applied_version: u64,
    /// What the last reconcile did.
    pub outcome: ApplyOutcome,
    /// The [`DesiredHostConfig::version`](crate::DesiredHostConfig::version) the
    /// agent refused, set exactly when [`outcome`](Self::outcome) is
    /// [`Rejected`](ApplyOutcome::Rejected). The panel stops handing over that
    /// config and shows why.
    pub refused_version: Option<u64>,
    /// Errors and warnings from the last reconcile, in any order.
    pub messages: Vec<ApplyMessage>,
    /// keepalived's view of every VRRP instance on this host.
    pub keepalived: Vec<KeepalivedState>,
    /// The result of every ARP probe the agent ran (IP-06).
    pub arp_probes: Vec<ArpProbeResult>,
    /// The gateway containers on this host.
    pub gateways: Vec<GatewayHealth>,
    /// Flat volume IDs of requested snippets present with the expected digest.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub applied_addon_snippets: Vec<String>,
}

impl AgentReport {
    /// The panel's side of rule 3: a report is a fact, so a newer minor is
    /// **accepted** and the parts this build knows are used — only a different
    /// major is refused. [`decode`](crate::decode) already applies rule 1, so
    /// this is the optional extra check that also tells the caller whether
    /// unknown fields may be present in the report.
    pub fn check_supported_by(&self, supported: ProtocolVersion) -> Result<Compatibility> {
        supported.accepts(self.protocol_version)
    }

    /// Checks that the report makes sense on its own: a rejected config must name
    /// the version it refused, an applied one must not, and every message and
    /// hostname must say something. Whether the facts are *true* is the agent's
    /// business.
    pub fn validate(&self) -> Result<()> {
        if self.agent_version.trim().is_empty() {
            return Err(ProtocolError::Empty {
                field: "agent_version",
            });
        }
        match self.outcome {
            ApplyOutcome::Rejected if self.refused_version.is_none() => {
                return Err(ProtocolError::Inconsistent(
                    "outcome is rejected but refused_version is missing",
                ));
            }
            ApplyOutcome::Applied | ApplyOutcome::PartiallyApplied
                if self.refused_version.is_some() =>
            {
                return Err(ProtocolError::Inconsistent(
                    "refused_version is set but outcome is not rejected",
                ));
            }
            // ApplyOutcome::Unknown comes from a newer agent: this build cannot
            // police what it does not know, and the rest of the report stands.
            _ => {}
        }
        for message in &self.messages {
            if message.message.trim().is_empty() {
                return Err(ProtocolError::Empty {
                    field: "apply message",
                });
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::version::PROTOCOL_VERSION;

    fn id(n: u128) -> ResourceId {
        format!("01936f8a-0000-7000-8000-{n:012}")
            .parse()
            .expect("fixture UUID")
    }

    fn report(outcome: ApplyOutcome, refused_version: Option<u64>) -> AgentReport {
        AgentReport {
            protocol_version: PROTOCOL_VERSION,
            host_id: id(1),
            agent_version: "0.0.0".to_owned(),
            applied_version: 3,
            outcome,
            refused_version,
            messages: Vec::new(),
            keepalived: vec![KeepalivedState {
                instance: "vrrp-pool".to_owned(),
                state: VrrpState::Master,
                held_addresses: vec![Ipv4Addr::new(10, 10, 40, 101)],
            }],
            arp_probes: Vec::new(),
            gateways: Vec::new(),
            applied_addon_snippets: Vec::new(),
        }
    }

    #[test]
    fn a_refused_config_names_its_version() {
        assert!(report(ApplyOutcome::Rejected, Some(4)).validate().is_ok());
        assert!(matches!(
            report(ApplyOutcome::Rejected, None).validate(),
            Err(ProtocolError::Inconsistent(_))
        ));
        assert!(matches!(
            report(ApplyOutcome::Applied, Some(4)).validate(),
            Err(ProtocolError::Inconsistent(_))
        ));
    }

    #[test]
    fn an_empty_message_is_refused() {
        let mut report = report(ApplyOutcome::PartiallyApplied, None);
        report.messages.push(ApplyMessage {
            section: ConfigSection::NatRules,
            severity: Severity::Error,
            resource_id: Some(id(2)),
            message: "   ".to_owned(),
        });
        assert!(matches!(
            report.validate(),
            Err(ProtocolError::Empty {
                field: "apply message"
            })
        ));
    }

    #[test]
    fn a_report_with_values_only_a_newer_agent_knows_still_decodes() {
        // Rule 2: the report-side enums have Unknown fallbacks, so the known
        // facts survive instead of the whole report being lost.
        let value = serde_json::json!({
            "protocol_version": { "major": 1, "minor": 4 },
            "host_id": "01936f8a-0000-7000-8000-000000000001",
            "agent_version": "0.0.0",
            "applied_version": 7,
            "outcome": "deferred",
            "refused_version": null,
            "messages": [{ "section": "firewall", "severity": "critical",
                           "resource_id": null, "message": "a newer section" }],
            "keepalived": [{ "instance": "vrrp-pool", "state": "INIT",
                             "held_addresses": ["10.10.40.101"] }],
            "arp_probes": [],
            "gateways": []
        });
        let report: AgentReport = serde_json::from_value(value).expect("forward compatible");

        assert_eq!(report.outcome, ApplyOutcome::Unknown);
        assert_eq!(report.applied_version, 7);
        assert_eq!(report.messages[0].section, ConfigSection::Unknown);
        assert_eq!(report.messages[0].severity, Severity::Unknown);
        assert_eq!(report.keepalived[0].state, VrrpState::Unknown);
        // The known facts are still there.
        assert_eq!(report.keepalived[0].held_addresses.len(), 1);
        report.validate().expect("a newer-minor report is valid");
    }

    #[test]
    fn the_panel_accepts_a_newer_minor_report_but_a_different_major() {
        let mut report = report(ApplyOutcome::Applied, None);
        report.protocol_version = ProtocolVersion::new(1, 4);
        assert_eq!(
            report.check_supported_by(PROTOCOL_VERSION),
            Ok(Compatibility::PeerNewer)
        );
        report.protocol_version = ProtocolVersion::new(2, 0);
        assert!(matches!(
            report.check_supported_by(PROTOCOL_VERSION),
            Err(ProtocolError::MajorMismatch { .. })
        ));
    }

    #[test]
    fn an_empty_agent_version_is_refused() {
        let mut report = report(ApplyOutcome::Applied, None);
        report.agent_version.clear();
        assert!(matches!(
            report.validate(),
            Err(ProtocolError::Empty {
                field: "agent_version"
            })
        ));
    }
}
