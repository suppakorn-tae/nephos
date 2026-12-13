//! Run a bounded IPv4 duplicate-address probe and classify the result.

use std::net::Ipv4Addr;

use nephos_proto::{ArpProbeResult, ArpProbeTarget};

use crate::host::{Host, HostError};

// Keep the interval in sync with the host runner's completion check.
pub(crate) const ARPING_ARGS: &[&str] = &["-D", "-c", "1", "-i", "2", "-w", "3", "-I"];
const SENT_ONE: &str = "Sent 1 probes (1 broadcast(s))";
const SENT_NONE: &str = "Sent 0 probes (0 broadcast(s))";

pub(crate) fn valid_interface(interface: &str) -> bool {
    !interface.is_empty()
        && interface.len() <= 15
        && !matches!(interface, "." | "..")
        && !interface.starts_with('-')
        && interface
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_-.".contains(&byte))
}

// The node cycle starts using these types and functions in #731.
#[allow(dead_code)]
#[derive(Debug)]
pub(crate) enum ProbeOutcome {
    Replied { mac: Option<String> },
    NoReply,
    Error { kind: ProbeError },
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum ProbeError {
    #[error("invalid ARP probe interface")]
    InvalidInterface,
    #[error(transparent)]
    Host(HostError),
    #[error("inconclusive arping output (stderr: {stderr})")]
    Inconclusive { stderr: String },
}

impl ProbeOutcome {
    /// The wire type represents completed probes only. Preserve errors for the caller.
    #[allow(dead_code)] // Used by the node cycle in #731.
    pub(crate) fn into_report(self, target: &ArpProbeTarget) -> Result<ArpProbeResult, ProbeError> {
        let (conflict, answered_by) = match self {
            Self::Replied { mac } => (true, mac),
            Self::NoReply => (false, None),
            Self::Error { kind } => return Err(kind),
        };
        Ok(ArpProbeResult {
            ip_id: target.ip_id,
            address: target.address,
            interface: target.interface.clone(),
            conflict,
            answered_by,
        })
    }
}

#[allow(dead_code)] // Used by the node cycle in #731.
pub(crate) fn probe_address(host: &dyn Host, interface: &str, address: Ipv4Addr) -> ProbeOutcome {
    if !valid_interface(interface) {
        return ProbeOutcome::Error {
            kind: ProbeError::InvalidInterface,
        };
    }
    let address = address.to_string();
    let mut args = ARPING_ARGS.to_vec();
    args.extend([interface, "--", &address]);
    let output = match host.run("arping", &args, None) {
        Ok(output) => output,
        Err(error) => {
            return ProbeOutcome::Error {
                kind: ProbeError::Host(error),
            };
        }
    };

    // RealHost checks for probe completion before passing through the DAD output.
    if output.stderr.is_empty()
        && let Some(outcome) =
            classify_transcript(&output.stdout, output.success, interface, &address)
    {
        return outcome;
    }
    ProbeOutcome::Error {
        kind: ProbeError::Inconclusive {
            stderr: output.stderr,
        },
    }
}

fn classify_transcript(
    stdout: &str,
    success: bool,
    interface: &str,
    address: &str,
) -> Option<ProbeOutcome> {
    // With the fixed Debian iputils DAD arguments, at most one packet is
    // sent and the probe finishes on the first answer or the receive timer.
    let (header, body) = stdout.strip_suffix('\n')?.split_once('\n')?;
    if header != format!("ARPING {address} from 0.0.0.0 {interface}") {
        return None;
    }

    let (body, received) = body.rsplit_once('\n')?;
    match (success, received) {
        (true, "Received 0 response(s)") if body == SENT_ONE => Some(ProbeOutcome::NoReply),
        (false, "Received 1 response(s)") => {
            let (reply, sent) = body.split_once('\n')?;
            if !matches!(sent, SENT_ONE | SENT_NONE) {
                return None;
            }
            reply_outcome(reply, address)
        }
        _ => None,
    }
}

fn reply_outcome(reply: &str, address: &str) -> Option<ProbeOutcome> {
    let mut fields = reply.split_whitespace();
    if !matches!(fields.next()?, "Unicast" | "Broadcast")
        || !matches!(fields.next()?, "reply" | "request")
        || fields.next()? != "from"
        || fields.next()? != address
    {
        return None;
    }
    let mac = fields.next().and_then(parse_mac);
    Some(ProbeOutcome::Replied { mac })
}

fn parse_mac(field: &str) -> Option<String> {
    let mac = field.strip_prefix('[')?.strip_suffix(']')?;
    (mac.len() == 17
        && mac
            .split(':')
            .all(|octet| octet.len() == 2 && octet.bytes().all(|byte| byte.is_ascii_hexdigit())))
    .then(|| mac.to_ascii_lowercase())
}

#[cfg(test)]
mod tests;
