//! Refusing a message: the answer a receiver sends when it will not interpret
//! what it was given.
//!
//! This is the protocol-level "no" (compatibility rules 1 and 4 in the crate
//! docs), used by both sides:
//!
//! - the panel answers an agent's report whose major it does not know with
//!   [`RejectReason::UnknownMajor`];
//! - the agent answers a config it cannot decode with
//!   [`RejectReason::UnsupportedMinor`] (when the message claims a newer minor)
//!   or [`RejectReason::Malformed`];
//! - a body that is not a `nephos-proto` message at all is `Malformed` too.
//!
//! Use [`decode`](crate::decode) for the whole receive path: it peeks the
//! version envelope, applies rule 1, decodes, and builds the right
//! [`MessageRejected`] on the way out. The constructors here are for callers
//! that decode themselves.
//!
//! "I understood the message but will not apply it" is *not* this type: that is
//! an [`AgentReport`](crate::AgentReport) with
//! [`ApplyOutcome::Rejected`](crate::ApplyOutcome::Rejected), because the panel
//! needs the per-section facts along with the refusal.

use serde::{Deserialize, Serialize};

use crate::error::{ProtocolError, Result};
use crate::version::ProtocolVersion;

/// Why a message was refused. The reasons map one-to-one onto the compatibility
/// rule, so a peer can tell "upgrade me" from "you broke the body".
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RejectReason {
    /// The message's major version is not one this endpoint implements. Never
    /// interpreted across majors (rule 1).
    UnknownMajor,
    /// The major is known, the message claims a newer minor, and it does not
    /// decode — most likely a value this build does not know yet. Refused rather
    /// than guessed (rule 4).
    UnsupportedMinor,
    /// The major is known and the minor is not newer, but the body is not a
    /// message this build can read — including a body with no readable version
    /// envelope. Never answered by guessing (rule 4).
    Malformed,
    /// Something this build does not know sent the rejection: a newer peer added
    /// a reason in a minor bump. Receive-only, never written by a conforming
    /// sender; the [`detail`](MessageRejected::detail) still explains it.
    #[serde(other)]
    Unknown,
}

/// Classifies a message that did not decode, from the two versions alone: read
/// `protocol_version` off the raw body first
/// ([`peek_protocol_version`](crate::peek_protocol_version)), then call this
/// with the result.
///
/// Implements rules 1 and 4 of the compatibility rule in one place, so neither
/// the panel nor the agent has to re-derive it: a different major is
/// [`UnknownMajor`](RejectReason::UnknownMajor); the same major with a newer
/// minor is [`UnsupportedMinor`](RejectReason::UnsupportedMinor); anything else
/// that fails to decode is [`Malformed`](RejectReason::Malformed).
pub fn classify_decode_failure(
    supported: ProtocolVersion,
    received: ProtocolVersion,
) -> RejectReason {
    if supported.major != received.major {
        RejectReason::UnknownMajor
    } else if received.is_newer_than(supported) {
        RejectReason::UnsupportedMinor
    } else {
        RejectReason::Malformed
    }
}

/// A refused message, with the version the sender used and the one that was
/// refused, so the peer can decide whether to upgrade.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageRejected {
    /// Version of the protocol this rejection is written in: the sender's own.
    pub protocol_version: ProtocolVersion,
    /// The version stamped on the message that was refused, or
    /// [`ProtocolVersion::UNKNOWN`] when the body carried no readable envelope.
    pub received_version: ProtocolVersion,
    /// Why it was refused; see [`RejectReason`].
    pub reason: RejectReason,
    /// One sentence naming what the peer should do, for the agent's log and the
    /// panel's host view.
    pub detail: String,
}

impl MessageRejected {
    /// The answer for a body that carried no readable version envelope: it
    /// cannot be classified, so it is [`Malformed`](RejectReason::Malformed) and
    /// [`received_version`](Self::received_version) is
    /// [`ProtocolVersion::UNKNOWN`].
    pub fn unreadable(supported: ProtocolVersion, detail: impl Into<String>) -> Self {
        Self {
            protocol_version: supported,
            received_version: ProtocolVersion::UNKNOWN,
            reason: RejectReason::Malformed,
            detail: detail.into(),
        }
    }

    /// The answer for a body with a readable version that did not decode: the
    /// reason comes from [`classify_decode_failure`], so the two sides cannot
    /// disagree on `UnknownMajor` / `UnsupportedMinor` / `Malformed`.
    pub fn undecodable(
        supported: ProtocolVersion,
        received: ProtocolVersion,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            protocol_version: supported,
            received_version: received,
            reason: classify_decode_failure(supported, received),
            detail: detail.into(),
        }
    }

    /// Checks that [`detail`](Self::detail) says something and that the reason
    /// matches the two versions (via [`classify_decode_failure`]). A rejection
    /// whose reason contradicts its versions would send the peer down the wrong
    /// upgrade path. [`RejectReason::Unknown`] is accepted: it comes from a newer
    /// peer and this build cannot second-guess it.
    pub fn validate(&self) -> Result<()> {
        if self.detail.trim().is_empty() {
            return Err(ProtocolError::Empty { field: "detail" });
        }
        if self.reason == RejectReason::Unknown {
            return Ok(());
        }
        let expected = if self.received_version == ProtocolVersion::UNKNOWN {
            // No readable envelope: the only honest answer is "malformed".
            RejectReason::Malformed
        } else {
            classify_decode_failure(self.protocol_version, self.received_version)
        };
        if self.reason != expected {
            return Err(ProtocolError::Inconsistent(
                "rejection reason does not match the two protocol versions",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rejection_without_a_version_is_malformed() {
        let rejected = MessageRejected::unreadable(
            ProtocolVersion::new(1, 0),
            "the body has no protocol_version",
        );
        assert_eq!(rejected.received_version, ProtocolVersion::UNKNOWN);
        assert_eq!(rejected.reason, RejectReason::Malformed);
        assert!(rejected.validate().is_ok());
    }

    #[test]
    fn the_reason_follows_the_versions() {
        let supported = ProtocolVersion::new(1, 0);

        let major =
            MessageRejected::undecodable(supported, ProtocolVersion::new(2, 0), "unknown major");
        assert_eq!(major.reason, RejectReason::UnknownMajor);
        assert!(major.validate().is_ok());

        let minor =
            MessageRejected::undecodable(supported, ProtocolVersion::new(1, 4), "unknown value");
        assert_eq!(minor.reason, RejectReason::UnsupportedMinor);
        assert!(minor.validate().is_ok());

        let malformed = MessageRejected::undecodable(supported, supported, "not a message");
        assert_eq!(malformed.reason, RejectReason::Malformed);
        assert!(malformed.validate().is_ok());
    }

    #[test]
    fn a_contradictory_rejection_is_refused() {
        let supported = ProtocolVersion::new(1, 0);
        let mut rejected =
            MessageRejected::undecodable(supported, ProtocolVersion::new(1, 0), "not a message");
        rejected.reason = RejectReason::UnknownMajor;
        assert!(matches!(
            rejected.validate(),
            Err(ProtocolError::Inconsistent(_))
        ));
    }

    #[test]
    fn a_reason_from_a_newer_peer_is_accepted() {
        let rejected = MessageRejected {
            protocol_version: ProtocolVersion::new(1, 0),
            received_version: ProtocolVersion::new(1, 4),
            reason: RejectReason::Unknown,
            detail: "a newer panel added a reason".to_owned(),
        };
        assert!(rejected.validate().is_ok());
    }
}
