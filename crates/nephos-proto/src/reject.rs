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
    /// message this build can read. Never answered by guessing (rule 4).
    Malformed,
}

/// Classifies a message that did not decode, from the two versions alone: read
/// `protocol_version` off the raw body first, then call this with the result.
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
    /// The version stamped on the message that was refused.
    pub received_version: ProtocolVersion,
    /// Why it was refused; see [`RejectReason`].
    pub reason: RejectReason,
    /// One sentence naming what the peer should do, for the agent's log and the
    /// panel's host view.
    pub detail: String,
}

impl MessageRejected {
    /// Checks that the reason matches the two versions (via
    /// [`classify_decode_failure`]) and that [`detail`](Self::detail) says
    /// something. A rejection whose reason contradicts its versions would send
    /// the peer down the wrong upgrade path.
    pub fn validate(&self) -> Result<()> {
        if self.detail.trim().is_empty() {
            return Err(ProtocolError::Empty { field: "detail" });
        }
        let expected = classify_decode_failure(self.protocol_version, self.received_version);
        if self.reason != expected {
            return Err(ProtocolError::Inconsistent(
                "rejection reason does not match the two protocol versions",
            ));
        }
        Ok(())
    }
}
