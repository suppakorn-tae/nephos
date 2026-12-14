//! The wire protocol between the panel and `nephos-node`, the host agent (AD-03).
//!
//! The panel never gets root access to a host: it sends **desired state** and the
//! agent turns it into `nftables`, VRF routes, `keepalived` config and gateway
//! files itself. This crate is the one owner of the bodies that travel — no I/O,
//! no network, no Proxmox access, so both sides and their tests can share them.
//!
//! # What travels
//!
//! | Message | Direction | Body |
//! |---|---|---|
//! | [`EnrolmentRequest`] / [`EnrolmentResponse`] | agent → panel, panel → agent | [`enrolment`] |
//! | [`DesiredHostConfig`] | panel → agent | [`config`] |
//! | [`AgentReport`] | agent → panel | [`report`] |
//! | [`MessageRejected`] | either way | [`reject`] |
//!
//! Each is the body of one HTTPS request or response (the transport and the
//! mutual-TLS identities are the agent's and panel's business). Every message
//! carries `protocol_version`, in the same envelope shape in every version.
//!
//! # Receiving a message
//!
//! Do not decode first and work out the version afterwards — a body that fails
//! to decode cannot tell you *why*, and rules 1 and 4 need that before you
//! answer. Use [`decode`], which peeks the envelope, applies rule 1, decodes,
//! and returns the [`MessageRejected`] to answer with on failure:
//!
//! ```rust
//! use nephos_proto::{decode, DesiredHostConfig, PROTOCOL_VERSION};
//!
//! /// The agent's receive path: decode, then decide whether to apply.
//! fn receive(body: &[u8]) -> Result<DesiredHostConfig, String> {
//!     let config: DesiredHostConfig = decode(body, PROTOCOL_VERSION)
//!         // Rule 1/4: answer 4xx with this body; `reason` says which.
//!         .map_err(|rejected| format!("refused: {}", rejected.detail))?;
//!     // Rule 3: decoding is not permission to act on what you do not implement.
//!     config
//!         .check_supported_by(PROTOCOL_VERSION)
//!         .map_err(|error| format!("refused: {error}"))?;
//!     config.validate().map_err(|error| error.to_string())?;
//!     Ok(config)
//! }
//!
//! # let body: &[u8] = br#"{
//! #   "protocol_version": { "major": 1, "minor": 0 },
//! #   "host_id": "01936f8a-0000-7000-8000-000000000001", "version": 1,
//! #   "nat_rules": [], "vrf_routes": [], "keepalived_instances": [],
//! #   "gateways": [], "arp_probes": []
//! # }"#;
//! assert!(receive(body).is_ok());
//! ```
//!
//! # Protocol version and the compatibility rule
//!
//! [`PROTOCOL_VERSION`] is what this build implements; [`ProtocolVersion`] is a
//! `major.minor` pair and every message carries one. The rule:
//!
//! 1. **`major` must match.** A different major is never interpreted: answer
//!    [`MessageRejected`] with [`RejectReason::UnknownMajor`] — the panel for a
//!    report, the agent for a config. [`decode`] does this for you.
//! 2. **A `minor` bump may only change what a receiver can degrade safely**,
//!    because decoding is all-or-nothing. Safe: new **optional fields** (ignored
//!    by older receivers) and new **values of the report-side enums**
//!    ([`ApplyOutcome`], [`Severity`], [`ConfigSection`], [`VrrpState`],
//!    [`RejectReason`]) — each has an `Unknown` fallback, so a newer-minor report
//!    still decodes and its known facts survive. **Not** safe: anything a
//!    receiver must act on, in particular a new [`NatRule`] kind. An agent cannot
//!    apply a rule it does not understand and dropping it silently would be
//!    worse, so such a config fails to decode and is refused with
//!    [`RejectReason::UnsupportedMinor`] (rule 4) instead of being half-applied.
//! 3. **A receiver only acts on what it implements.** An agent must not apply a
//!    config written in a newer minor than it implements: it keeps the previous
//!    config and reports [`ApplyOutcome::Rejected`] with
//!    [`AgentReport::refused_version`] and a reason naming both versions
//!    ([`DesiredHostConfig::check_supported_by`]). A report is a fact, not a
//!    request, so the panel **does** accept a newer-minor report and uses what it
//!    knows ([`AgentReport::check_supported_by`]).
//! 4. **Nothing is guessed.** A body that cannot be decoded is refused with
//!    [`RejectReason::UnsupportedMinor`] when it claims a newer minor, otherwise
//!    [`RejectReason::Malformed`]; a body with no readable envelope is
//!    `Malformed` with [`ProtocolVersion::UNKNOWN`] as the received version
//!    ([`MessageRejected::unreadable`]). A missing *required* field is always a
//!    decode error — never read as "empty", so an absent section can never
//!    silently mean "delete everything".
//!
//! A version bump therefore does not make every change order-free. **Report-side**
//! changes may be deployed with the panel first (it accepts newer-minor reports).
//! **Config-side** changes need the **agents upgraded first**: until then an old
//! agent refuses a newer-minor config and keeps its last applied revision, so a
//! panel that starts writing the new minor too early stalls it. A new [`NatRule`]
//! kind or a major bump needs both ends together. The full rule and roll-out
//! order are in [`version`] and `README.md`.
//!
//! # Units and optionality
//!
//! Addresses are `std::net` types, VRF ids are the VPC's `vpcs.vrf_vni`, MTUs are
//! bytes ([`VPC_MTU`] = 1450 in phase 1, AD-12), intervals are seconds, versions
//! are monotonic `u64`s from the database. A field that is not always meaningful
//! is `Option<…>` and says so; a config section is a `Vec` that is complete for
//! the host, so empty means "none of these" (ARC-03: applying twice is the same).
//!
//! ```rust
//! use nephos_proto::{DesiredHostConfig, PROTOCOL_VERSION};
//!
//! let config: DesiredHostConfig = serde_json::from_str(r#"{
//!   "protocol_version": { "major": 1, "minor": 3 },
//!   "host_id": "01936f8a-0000-7000-8000-000000000007",
//!   "version": 3,
//!   "nat_rules": [],
//!   "vrf_routes": [],
//!   "keepalived_instances": [],
//!   "gateways": [],
//!   "arp_probes": [],
//!   "vpc_firewalls": []
//! }"#)?;
//!
//! assert_eq!(config.protocol_version, PROTOCOL_VERSION);
//! assert_eq!(config.version, 3);
//! assert_eq!(nephos_proto::VPC_MTU, 1450); // AD-12
//! // Nothing to apply is a valid, complete config for a host with no exit duties.
//! config.validate()?;
//! config.check_supported_by(PROTOCOL_VERSION)?;
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```

pub mod config;
pub mod enrolment;
pub mod error;
pub mod reject;
pub mod report;
mod tailscale;
pub mod tunnel;
pub mod version;
pub mod wire;

pub use config::{
    ADDON_SNIPPET_MAX_BYTES, ADDON_SNIPPET_MAX_COUNT, ADDON_SNIPPET_TOTAL_BYTES, AddonSnippet,
    AgentRelease, ArpProbeTarget, DesiredHostConfig, DhcpReservation, EgressSnat, FirewallAction,
    FirewallProtocol, GatewayConfig, KeepalivedInstance, MTU_MAX, MTU_MIN, NatRule, OneToOneNat,
    OneToOneRouting, VPC_MTU, VpcFirewall, VpcFirewallRule, VrfEgressRoute,
};
pub use enrolment::{EnrolmentRequest, EnrolmentResponse};
pub use error::{ProtocolError, Result};
pub use reject::{MessageRejected, RejectReason, classify_decode_failure};
pub use report::{
    AgentReport, ApplyMessage, ApplyOutcome, ArpProbeResult, ConfigSection, GatewayHealth,
    KeepalivedState, Severity, VrrpState,
};
pub use tailscale::{TailscaleAuthKey, TailscaleConfig};
pub use tunnel::{TunnelConfig, TunnelToken};
pub use version::{
    ADDON_SNIPPETS_VERSION, Compatibility, PAIR_ROUTING_VERSION, PROTOCOL_VERSION, ProtocolVersion,
    VPC_FIREWALL_VERSION,
};
pub use wire::{decode, peek_protocol_version};
