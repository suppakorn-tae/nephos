//! The protocol version every message carries, and the compatibility rule that
//! decides whether two endpoints can talk.
//!
//! # The compatibility rule
//!
//! The version is a pair, `major.minor`. Every message starts with a
//! `protocol_version` object, `{"major": 1, "minor": 0}`, and that envelope has
//! the same shape in every version: it is what lets a receiver find out what it
//! is looking at before decoding anything else (see
//! [`peek_protocol_version`](crate::peek_protocol_version)).
//!
//! 1. **`major` must match.** A different major names an incompatible generation
//!    and is never interpreted. The receiver answers
//!    [`MessageRejected`](crate::MessageRejected) with
//!    [`RejectReason::UnknownMajor`](crate::RejectReason::UnknownMajor): the panel
//!    does this for a report, the agent for a config. Bump the major for anything
//!    a receiver cannot ignore — a field's meaning changes, a field becomes
//!    required, a value's type changes.
//! 2. **A `minor` bump may only change what a receiver can degrade safely.**
//!    Decoding is all-or-nothing: serde fails the whole body on one value it does
//!    not know, so "additive" is defined by these three cases:
//!    - **Optional fields** — older receivers ignore them. Safe.
//!    - **New values of the report-side enums** —
//!      [`ApplyOutcome`](crate::ApplyOutcome), [`Severity`](crate::Severity),
//!      [`ConfigSection`](crate::ConfigSection), [`VrrpState`](crate::VrrpState)
//!      and [`RejectReason`](crate::RejectReason) each have an
//!      `Unknown` fallback, so a newer-minor report still decodes and its known
//!      facts (applied version, ARP results, gateway health) survive. Safe.
//!    - **Anything a receiver must act on** — in particular a new
//!      [`NatRule`](crate::NatRule) kind — is **not** minor-compatible: an agent cannot apply a rule it does
//!      not understand, and silently dropping it would be worse, so the config
//!      fails to decode and is refused with
//!      [`RejectReason::UnsupportedMinor`](crate::RejectReason::UnsupportedMinor)
//!      (rule 4) instead of being half-applied. Adding such a value needs the
//!      roll-out order below, exactly like a major bump.
//! 3. **A receiver only acts on what it implements.** An agent must not apply a
//!    [`DesiredHostConfig`](crate::DesiredHostConfig) written in a newer minor
//!    than it implements: it leaves the previous config in place and reports
//!    `outcome: rejected`, the refused config `version`, and a message naming
//!    both versions — never a guess at what a new field means. Use
//!    [`DesiredHostConfig::check_supported_by`](crate::DesiredHostConfig::check_supported_by)
//!    for exactly this check. A report is a fact, not a request, so the panel
//!    **does** accept a newer-minor report and uses the parts it knows
//!    ([`AgentReport::check_supported_by`](crate::AgentReport::check_supported_by)).
//! 4. **Nothing is guessed.** A body that cannot be decoded is refused, never
//!    half-applied: [`RejectReason::UnsupportedMinor`](crate::RejectReason::UnsupportedMinor)
//!    when it claims a newer
//!    minor, [`RejectReason::Malformed`](crate::RejectReason::Malformed) otherwise.
//!    Read `protocol_version` from
//!    the raw body first and then decode — [`decode`](crate::decode) does exactly
//!    that and answers with the right [`MessageRejected`](crate::MessageRejected).
//!    A body with no readable envelope cannot be classified and is `Malformed`
//!    ([`ProtocolVersion::UNKNOWN`] is the version reported for it). A **missing
//!    required field is always a decode error**, never read as "empty", so an
//!    absent section cannot silently mean "delete everything".
//!
//! # Rolling out a version
//!
//! The rule keeps *running VMs* safe (NFR-01) but it does not make every change
//! order-free:
//!
//! - **Report-side change** (new report fields or new report enum values): deploy
//!   the **panel first**. It accepts and uses a newer-minor report, and the old
//!   fields it understands keep arriving.
//! - **Config-side change** (a new optional config field): deploy the **agents
//!   first**. Until they are upgraded, an old agent refuses the newer-minor
//!   config and keeps its last applied revision: nothing breaks, but the change
//!   does not land. A panel that starts writing the new minor before the agents
//!   are upgraded therefore stalls them, so the panel must keep writing the old
//!   minor until then (or the agents must be upgraded before it).
//! - **A new [`NatRule`](crate::NatRule) kind, or a major bump**: both ends together. The panel
//!   must not send a config to an agent whose major it no longer speaks.
//!
//! ```rust
//! use nephos_proto::{Compatibility, ProtocolVersion, PROTOCOL_VERSION};
//!
//! // The latest supported version.
//! assert_eq!(PROTOCOL_VERSION, ProtocolVersion::new(1, 3));
//!
//! // The same major, an older minor: fully understood.
//! assert_eq!(
//!     PROTOCOL_VERSION.accepts(ProtocolVersion::new(1, 0))?,
//!     Compatibility::PeerOlder
//! );
//! // The same major, a newer minor: decodes only where rule 2 allows it, and
//! // must not be acted on until this build implements it.
//! assert_eq!(
//!     PROTOCOL_VERSION.accepts(ProtocolVersion::new(1, 4))?,
//!     Compatibility::PeerNewer
//! );
//! // A different major: never interpreted.
//! assert!(PROTOCOL_VERSION.accepts(ProtocolVersion::new(2, 0)).is_err());
//! # Ok::<(), nephos_proto::ProtocolError>(())
//! ```

use serde::{Deserialize, Serialize};

use crate::error::{ProtocolError, Result};

/// First protocol version that enforces the VPC firewall snapshot.
pub const VPC_FIREWALL_VERSION: ProtocolVersion = ProtocolVersion::new(1, 1);

/// First protocol version that supports pool routing for a 1:1 NAT pair.
pub const PAIR_ROUTING_VERSION: ProtocolVersion = ProtocolVersion::new(1, 2);

/// First protocol version that stages VM add-on snippets on the host.
pub const ADDON_SNIPPETS_VERSION: ProtocolVersion = ProtocolVersion::new(1, 3);

/// The protocol version this build implements. Bump [`ProtocolVersion::minor`]
/// only for changes rule 2 allows (optional fields, report-side enum values);
/// bump [`ProtocolVersion::major`] for anything a receiver cannot ignore. See
/// the module docs and `README.md`.
pub const PROTOCOL_VERSION: ProtocolVersion = ADDON_SNIPPETS_VERSION;

/// A wire-format version, `major.minor`.
///
/// Both numbers are small and never negative; they are part of every message
/// and of the enrolment response, so a peer always knows what it is reading.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ProtocolVersion {
    /// The protocol generation. Must match on both sides.
    pub major: u16,
    /// Revision within the generation; only rule-2 changes may bump it.
    pub minor: u16,
}

impl ProtocolVersion {
    /// Builds a version. Kept `const` so [`PROTOCOL_VERSION`] is a constant.
    pub const fn new(major: u16, minor: u16) -> Self {
        Self { major, minor }
    }

    /// The version reported in a [`MessageRejected`](crate::MessageRejected) when
    /// the body carried no readable envelope at all. Never a real version: real
    /// majors start at 1, so this cannot be confused with one.
    pub const UNKNOWN: Self = Self::new(0, 0);

    /// True when `self` is the same major as `other` and a newer minor: `other`
    /// may carry fields or report-side values unknown here, so only the parts
    /// this build knows may be used.
    pub const fn is_newer_than(self, other: Self) -> bool {
        self.major == other.major && self.minor > other.minor
    }

    /// Applies the compatibility rule: `self` is the version this endpoint
    /// implements, `peer` the version stamped on a message it received.
    ///
    /// Fails only when the majors differ: a minor bump never changes what an
    /// existing field means, so this check is about *version*, not about whether
    /// the body decodes (rule 2: a newer-minor report decodes; a config using a
    /// [`NatRule`](crate::NatRule) kind this build does not know does not, and is
    /// refused by [`decode`](crate::decode) with `UnsupportedMinor`). Only
    /// [`Compatibility::Exact`] and [`Compatibility::PeerOlder`] mean every field
    /// is understood; [`Compatibility::PeerNewer`] means the caller must not
    /// *act* on what it does not implement (rule 3; see
    /// [`DesiredHostConfig::check_supported_by`](crate::DesiredHostConfig::check_supported_by)).
    pub const fn accepts(self, peer: Self) -> Result<Compatibility> {
        if self.major != peer.major {
            return Err(ProtocolError::MajorMismatch {
                supported: self.major,
                received: peer.major,
            });
        }
        Ok(if self.minor == peer.minor {
            Compatibility::Exact
        } else if peer.is_newer_than(self) {
            Compatibility::PeerNewer
        } else {
            Compatibility::PeerOlder
        })
    }
}

impl Default for ProtocolVersion {
    /// The version this build implements, so tests and fixtures do not repeat it.
    fn default() -> Self {
        PROTOCOL_VERSION
    }
}

impl std::fmt::Display for ProtocolVersion {
    /// Renders as `major.minor`, e.g. `1.0`, for logs and error messages.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}", self.major, self.minor)
    }
}

/// How a peer's version relates to the one this endpoint implements; see
/// [`ProtocolVersion::accepts`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Compatibility {
    /// Same major, same minor: every field is understood.
    Exact,
    /// Same major, the peer's minor is older: it will ignore fields it does not
    /// know, so a message written here still reaches it.
    PeerOlder,
    /// Same major, the peer's minor is newer: the message decodes (rule 2 kept
    /// it degradable), but fields and report-side values added after this
    /// build's minor are unknown and must not be acted on.
    PeerNewer,
}

impl Compatibility {
    /// True when the peer's message may carry fields or values this build does
    /// not know; a receiver must then only act on what it implements (rule 3).
    pub const fn peer_is_newer(self) -> bool {
        matches!(self, Self::PeerNewer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_and_older_minors_are_fully_understood() {
        let here = ProtocolVersion::new(1, 3);
        assert_eq!(here.accepts(here), Ok(Compatibility::Exact));
        assert_eq!(
            here.accepts(ProtocolVersion::new(1, 2)),
            Ok(Compatibility::PeerOlder)
        );
    }

    #[test]
    fn a_newer_minor_is_accepted_but_flagged() {
        let here = ProtocolVersion::new(1, 3);
        let newer = ProtocolVersion::new(1, 4);
        assert_eq!(here.accepts(newer), Ok(Compatibility::PeerNewer));
        assert!(here.accepts(newer).expect("accepted").peer_is_newer());
        assert!(newer.is_newer_than(here));
        assert!(!here.is_newer_than(newer));
    }

    #[test]
    fn a_different_major_is_never_interpreted() {
        let error = ProtocolVersion::new(1, 9)
            .accepts(ProtocolVersion::new(2, 0))
            .expect_err("major mismatch");
        assert!(matches!(
            error,
            ProtocolError::MajorMismatch {
                supported: 1,
                received: 2
            }
        ));
    }

    #[test]
    fn unknown_is_not_a_real_version() {
        assert_eq!(ProtocolVersion::UNKNOWN, ProtocolVersion::new(0, 0));
        assert!(ProtocolVersion::UNKNOWN.accepts(PROTOCOL_VERSION).is_err());
        assert_eq!(PROTOCOL_VERSION.to_string(), "1.3");
        assert_eq!(ProtocolVersion::default(), PROTOCOL_VERSION);
    }
}
