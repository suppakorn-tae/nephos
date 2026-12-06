//! The protocol version every message carries, and the compatibility rule that
//! decides whether two endpoints can talk.
//!
//! # The compatibility rule
//!
//! The version is a pair, `major.minor`. Every message starts with
//! [`protocol_version`](DesiredHostConfig::protocol_version), so both sides can
//! decide before they look at anything else.
//!
//! 1. **`major` must match.** It names a protocol generation. A receiver that
//!    does not know the major never tries to interpret the message: it answers
//!    with [`MessageRejected`](crate::MessageRejected) and
//!    [`RejectReason::UnknownMajor`](crate::RejectReason::UnknownMajor) — the
//!    panel does this for a report, the agent for a config. Majors change only
//!    for changes that cannot be ignored (a field's meaning changes, a field
//!    becomes required, a value type changes).
//! 2. **A newer `minor` is accepted, not rejected.** A minor bump may only add
//!    optional fields, new values of an existing enum, or new optional
//!    sections; it never changes what an existing field means. Receivers ignore
//!    fields they do not know, so a message from a newer peer still decodes —
//!    that is what makes rolling upgrades safe (NFR-01: running VMs do not
//!    depend on the panel being in step).
//! 3. **A receiver only acts on what it implements.** An agent must not apply a
//!    [`DesiredHostConfig`](crate::DesiredHostConfig) that asks for a newer
//!    minor than it implements: it leaves the previous config in place and
//!    reports `outcome: rejected`, the refused config `version`, and a message
//!    naming both versions — never a guess at what a new field might mean. Use
//!    [`DesiredHostConfig::check_supported_by`](crate::DesiredHostConfig::check_supported_by)
//!    for exactly this check. A report is a fact, not a request, so the panel
//!    accepts a newer-minor report and ignores the parts it does not know.
//! 4. **Nothing is guessed.** If a message claims a major this build knows but
//!    still does not decode — a new kind of NAT rule, say — the receiver
//!    refuses it: [`RejectReason::UnsupportedMinor`](crate::RejectReason::UnsupportedMinor)
//!    when the message also claims a newer minor,
//!    [`RejectReason::Malformed`](crate::RejectReason::Malformed) otherwise.
//!    Read `protocol_version` from the raw body first, then decode, so a
//!    decode failure can still be answered with the right reason.
//!
//! A minor bump therefore needs no coordination; a major bump needs both sides
//! upgraded, and the panel is expected to stop handing config to an agent whose
//! major it no longer speaks rather than let it refuse forever.
//!
//! ```rust
//! use nephos_proto::{Compatibility, ProtocolVersion, PROTOCOL_VERSION};
//!
//! // The panel writes config in the version it implements.
//! assert_eq!(PROTOCOL_VERSION, ProtocolVersion::new(1, 0));
//!
//! // The same major, an older minor: fully understood.
//! assert_eq!(
//!     PROTOCOL_VERSION.accepts(ProtocolVersion::new(1, 0))?,
//!     Compatibility::Exact
//! );
//! // The same major, a newer minor: decodes, but do not act on what you do not know.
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

/// The protocol version this build implements. Bump [`ProtocolVersion::minor`]
/// for additive changes only; bump [`ProtocolVersion::major`] for anything a
/// receiver cannot ignore (see the module docs and `README.md`).
pub const PROTOCOL_VERSION: ProtocolVersion = ProtocolVersion::new(1, 0);

/// A wire-format version, `major.minor`.
///
/// Both numbers are small and never negative; they are part of every message
/// and of the enrolment response, so a peer always knows what it is reading.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ProtocolVersion {
    /// The protocol generation. Must match on both sides.
    pub major: u16,
    /// Additive revision within the generation; a newer minor must be accepted.
    pub minor: u16,
}

impl ProtocolVersion {
    /// Builds a version. Kept `const` so [`PROTOCOL_VERSION`] is a constant.
    pub const fn new(major: u16, minor: u16) -> Self {
        Self { major, minor }
    }

    /// True when `self` is the same major as `other` and a newer minor: the
    /// fields `other` adds are unknown here and must be ignored, not guessed at.
    pub const fn is_newer_than(self, other: Self) -> bool {
        self.major == other.major && self.minor > other.minor
    }

    /// Applies the compatibility rule: `self` is the version this endpoint
    /// implements, `peer` the version stamped on a message it received.
    ///
    /// Fails only when the majors differ. A newer or older minor is fine: a
    /// minor bump is additive, so the message still decodes (rule 2 in the
    /// module docs) — but only [`Compatibility::Exact`] and
    /// [`Compatibility::PeerOlder`] mean every field is understood, and
    /// [`Compatibility::PeerNewer`] means the caller must not *act* on it
    /// (rule 3; see [`DesiredHostConfig::check_supported_by`](crate::DesiredHostConfig::check_supported_by)).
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
    /// Same major, the peer's minor is newer: the message decodes, but the
    /// fields added after this build's minor are unknown and must not be acted
    /// on.
    PeerNewer,
}

impl Compatibility {
    /// True when the peer's message may carry fields this build does not know;
    /// a receiver must then only act on what it implements (rule 3).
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
    fn default_is_the_version_this_build_implements() {
        assert_eq!(ProtocolVersion::default(), PROTOCOL_VERSION);
    }
}
