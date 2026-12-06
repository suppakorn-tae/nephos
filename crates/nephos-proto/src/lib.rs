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
//! carries `protocol_version`.
//!
//! # Protocol version and the compatibility rule
//!
//! [`PROTOCOL_VERSION`] is what this build implements; [`ProtocolVersion`] is a
//! `major.minor` pair and every message carries one. The rule:
//!
//! 1. **`major` must match.** A different major is never interpreted: answer
//!    [`MessageRejected`] with [`RejectReason::UnknownMajor`] — the panel for a
//!    report, the agent for a config.
//! 2. **A newer `minor` is accepted, not rejected.** A minor bump may only add
//!    optional fields, enum values or sections, never change what a field means.
//!    Unknown fields are ignored, so a message from a newer peer still decodes —
//!    rolling upgrades are safe and running VMs never wait for the panel (NFR-01).
//! 3. **A receiver only acts on what it implements.** An agent must not apply a
//!    config written in a newer minor than it implements: it keeps the previous
//!    config and reports [`ApplyOutcome::Rejected`] with
//!    [`AgentReport::refused_version`] and a reason naming both versions. Use
//!    [`DesiredHostConfig::check_supported_by`] before touching a host. A report
//!    is a fact, not a request, so the panel accepts a newer-minor report.
//! 4. **Nothing is guessed.** A body this build cannot decode is refused with
//!    [`RejectReason::UnsupportedMinor`] when it claims a newer minor, otherwise
//!    [`RejectReason::Malformed`]. Read `protocol_version` from the raw JSON
//!    first, then decode, so a decode failure can still be answered correctly.
//!    A missing *required* field is always an error (never read as "empty"), so a
//!    config can never silently turn into "delete everything".
//!
//! A minor bump therefore needs no coordination; a major bump needs both ends
//! upgraded, and the panel should stop handing config to an agent whose major it
//! no longer speaks. The same rule, spelled out, is in
//! [`version`](crate::version) and in `README.md`.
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
//!   "protocol_version": { "major": 1, "minor": 0 },
//!   "host_id": "01936f8a-0000-7000-8000-000000000007",
//!   "version": 3,
//!   "nat_rules": [],
//!   "vrf_routes": [],
//!   "keepalived_instances": [],
//!   "gateways": [],
//!   "arp_probes": []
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
pub mod version;

pub use config::{
    ArpProbeTarget, DesiredHostConfig, DhcpReservation, EgressSnat, GatewayConfig,
    KeepalivedInstance, MTU_MAX, MTU_MIN, NatRule, OneToOneNat, VPC_MTU, VrfEgressRoute,
};
pub use enrolment::{EnrolmentRequest, EnrolmentResponse};
pub use error::{ProtocolError, Result};
pub use reject::{MessageRejected, RejectReason, classify_decode_failure};
pub use report::{
    AgentReport, ApplyMessage, ApplyOutcome, ArpProbeResult, ConfigSection, GatewayHealth,
    KeepalivedState, Severity, VrrpState,
};
pub use version::{Compatibility, PROTOCOL_VERSION, ProtocolVersion};
