//! The errors this crate can raise: version mismatches a peer must report, and
//! values that break an invariant the docs state.
//!
//! Nothing here is I/O. A [`ProtocolError`] is either something to answer with
//! (a refused message) or something the sender built wrong (a failed
//! [`validate`](crate::DesiredHostConfig::validate)).

use std::net::Ipv4Addr;

use crate::version::ProtocolVersion;

/// A protocol version was not usable here, or a value broke a documented rule.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum ProtocolError {
    /// The peer speaks a different major version. Per the compatibility rule a
    /// message is never interpreted across majors; answer with
    /// [`MessageRejected`](crate::MessageRejected).
    #[error("protocol major {received} is not supported here: this build speaks major {supported}")]
    MajorMismatch {
        /// The major this build implements.
        supported: u16,
        /// The major the peer sent.
        received: u16,
    },
    /// The message decoded, but it asks for a newer minor than this build
    /// implements, so it must not be acted on (an agent refuses such config and
    /// reports why instead of guessing at fields it does not know).
    #[error(
        "message needs protocol {needed} but this build supports {supported}; refusing instead of guessing"
    )]
    UnsupportedVersion {
        /// The version the sender asked for.
        needed: ProtocolVersion,
        /// The version this build implements.
        supported: ProtocolVersion,
    },
    /// A string that identifies something was empty.
    #[error("{field} must not be empty")]
    Empty {
        /// The field that was empty.
        field: &'static str,
    },
    /// A string did not have the shape the docs require.
    #[error("{field} {value:?} is invalid")]
    Invalid {
        /// The field that was invalid.
        field: &'static str,
        /// The value that was rejected.
        value: String,
    },
    /// A number was outside its documented range.
    #[error("{field} {value} is outside {min}..={max}")]
    OutOfRange {
        /// The field that was out of range.
        field: &'static str,
        /// The value that was rejected.
        value: i64,
        /// The smallest legal value.
        min: i64,
        /// The largest legal value.
        max: i64,
    },
    /// Two entries would fight over the same thing (e.g. one VRRP virtual
    /// router id on one interface).
    #[error("duplicate {what}: {value}")]
    Duplicate {
        /// What collided.
        what: &'static str,
        /// The value that appeared twice.
        value: String,
    },
    /// A subnet field is not a `/24` network address (NET-02: only whole-octet
    /// sizes are used).
    #[error("{field} {value} must be a /24 network address (NET-02)")]
    NotSubnet {
        /// The field that was not a `/24`.
        field: &'static str,
        /// The address that was rejected.
        value: Ipv4Addr,
    },
    /// The body did not carry a usable version envelope. The body cannot be
    /// decoded and cannot even be given a version, so the answer is
    /// [`Malformed`](crate::RejectReason::Malformed).
    #[error("cannot read the version envelope: {0}")]
    NoVersion(String),
    /// A message contradicts its own fields (a rejection whose reason does not
    /// match its versions, a report whose outcome and refused version disagree).
    #[error("{0}")]
    Inconsistent(&'static str),
}

/// `Result` with a [`ProtocolError`].
pub type Result<T> = std::result::Result<T, ProtocolError>;
