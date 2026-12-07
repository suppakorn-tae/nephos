//! Reading a body: the version envelope first, then the message.
//!
//! Compatibility rules 1 and 4 need the version *before* the message: a receiver
//! must refuse a body it cannot read with the right reason, and it cannot guess
//! that reason from a decode error alone. Doing the peek here once is what stops
//! the panel and the agent from each writing their own partial parser.
//!
//! The envelope is the only part of the wire format that is fixed across all
//! versions: `{"protocol_version": {"major": 1, "minor": 0}, ...}`. Everything
//! else may change with a major bump, which is exactly why the major lives in a
//! shape every major agrees on.
//!
//! ```rust
//! use nephos_proto::{decode, peek_protocol_version, AgentReport, PROTOCOL_VERSION};
//!
//! let body = br#"{
//!   "protocol_version": { "major": 1, "minor": 0 },
//!   "host_id": "01936f8a-0000-7000-8000-000000000001",
//!   "agent_version": "0.0.0",
//!   "applied_version": 7,
//!   "outcome": "applied",
//!   "refused_version": null,
//!   "messages": [], "keepalived": [], "arp_probes": [], "gateways": []
//! }"#;
//!
//! // Rule 1 and rule 4: the version is read first, and a body that cannot be
//! // decoded comes back as the rejection to answer with, not as a bare error.
//! assert_eq!(
//!     peek_protocol_version(body).expect("envelope"),
//!     PROTOCOL_VERSION
//! );
//! let report: AgentReport = decode(body, PROTOCOL_VERSION).expect("a valid report");
//! assert_eq!(report.applied_version, 7);
//! ```

use serde::Deserialize;
use serde::de::DeserializeOwned;

use crate::error::{ProtocolError, Result};
use crate::reject::MessageRejected;
use crate::version::ProtocolVersion;

/// The fixed part of every message: just enough to decide what to do with the
/// rest. Unknown fields are ignored, as everywhere else in the protocol.
#[derive(Deserialize)]
struct Envelope {
    protocol_version: ProtocolVersion,
}

/// Reads only the version envelope of a raw JSON body, without decoding the
/// message.
///
/// Fails when the body is not a JSON message with a `protocol_version` object,
/// or when the version is not a real one (major `0`). Such a body cannot be
/// classified further, so the answer is
/// [`MessageRejected::unreadable`](crate::MessageRejected::unreadable), i.e.
/// `Malformed`.
///
/// Use this when you want the version for logging or for your own decoder; use
/// [`decode`] for the complete receive path.
pub fn peek_protocol_version(body: &[u8]) -> Result<ProtocolVersion> {
    let envelope: Envelope = serde_json::from_slice(body)
        .map_err(|error| ProtocolError::NoVersion(error.to_string()))?;
    if envelope.protocol_version.major == 0 {
        return Err(ProtocolError::NoVersion(
            "major must be at least 1".to_owned(),
        ));
    }
    Ok(envelope.protocol_version)
}

/// Decodes one message from a raw JSON body, applying rules 1 and 4 of the
/// compatibility rule:
///
/// 1. read the version envelope ([`peek_protocol_version`]);
/// 2. refuse a different major without looking at the rest;
/// 3. decode the rest — unknown fields are ignored (rule 2);
/// 4. if that fails, answer with the right [`MessageRejected`] — `Malformed`
///    when the body had no readable version or claims a minor this build
///    implements, `UnsupportedMinor` when it claims a newer one.
///
/// The error is the rejection body to send back, so a caller never has to
/// re-derive a reason. On success the caller still owns rule 3: an agent must
/// call [`DesiredHostConfig::check_supported_by`](crate::DesiredHostConfig::check_supported_by)
/// before applying, because a newer-minor config can decode and still not be
/// safe to act on.
pub fn decode<T: DeserializeOwned>(
    body: &[u8],
    supported: ProtocolVersion,
) -> std::result::Result<T, MessageRejected> {
    let received = match peek_protocol_version(body) {
        Ok(version) => version,
        Err(error) => return Err(MessageRejected::unreadable(supported, error.to_string())),
    };

    if supported.accepts(received).is_err() {
        return Err(MessageRejected::undecodable(
            supported,
            received,
            format!("this endpoint speaks protocol {supported}, the body is {received}"),
        ));
    }

    serde_json::from_slice(body).map_err(|error| {
        MessageRejected::undecodable(
            supported,
            received,
            format!(
                "the body is not a valid {} in protocol {received}: {error}",
                std::any::type_name::<T>()
            ),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_envelope_is_read_without_the_message() {
        let body = br#"{"protocol_version": {"major": 1, "minor": 3}, "any": "thing"}"#;
        assert_eq!(peek_protocol_version(body), Ok(ProtocolVersion::new(1, 3)));
    }

    #[test]
    fn a_body_without_an_envelope_cannot_be_peeked() {
        for body in [
            &b"not json"[..],
            br#"{"host_id": "01936f8a-0000-7000-8000-000000000001"}"#,
            br#"{"protocol_version": {"major": 1}}"#,
            br#"{"protocol_version": "1.0"}"#,
            br#"{"protocol_version": {"major": 0, "minor": 0}}"#,
            br#"[1, 2, 3]"#,
        ] {
            assert!(
                matches!(
                    peek_protocol_version(body),
                    Err(ProtocolError::NoVersion(_))
                ),
                "must not be treated as a versioned body: {}",
                String::from_utf8_lossy(body)
            );
        }
    }
}
