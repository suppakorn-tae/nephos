//! Run a bounded IPv4 duplicate-address probe and classify the result.

use std::net::Ipv4Addr;

use nephos_proto::{ArpProbeResult, ArpProbeTarget};

use crate::host::{Host, HostError};

pub(crate) const ARPING_ARGS: &[&str] = &["-D", "-c", "1", "-w", "2", "-I"];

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

    // Require a normal DAD summary and empty stderr. RealHost also reports
    // signals handled by arping on stderr, even when the status appears clean.
    if output.stderr.is_empty() {
        let responses = summary_count(&output.stdout, "Received ", "response(s)");
        match (output.success, responses) {
            (false, Some(1..)) => {
                return ProbeOutcome::Replied {
                    mac: reply_mac(&output.stdout, &address),
                };
            }
            (true, Some(0)) if summary_count(&output.stdout, "Sent ", "probes") == Some(1) => {
                return ProbeOutcome::NoReply;
            }
            _ => {}
        }
    }
    ProbeOutcome::Error {
        kind: ProbeError::Inconclusive {
            stderr: output.stderr,
        },
    }
}

fn summary_count(stdout: &str, prefix: &str, unit: &str) -> Option<u32> {
    stdout.lines().find_map(|line| {
        let (count, rest) = line.strip_prefix(prefix)?.split_once(' ')?;
        (rest.split_whitespace().next()? == unit)
            .then(|| count.parse().ok())
            .flatten()
    })
}

fn reply_mac(stdout: &str, address: &str) -> Option<String> {
    stdout.lines().find_map(|line| {
        let mut fields = line.split_whitespace();
        let (delivery, kind, from, sender, mac) = (
            fields.next()?,
            fields.next()?,
            fields.next()?,
            fields.next()?,
            fields.next()?,
        );
        if !matches!(delivery, "Unicast" | "Broadcast")
            || !matches!(kind, "reply" | "request")
            || from != "from"
            || sender != address
        {
            return None;
        }
        let mac = mac.strip_prefix('[')?.strip_suffix(']')?;
        (mac.len() == 17
            && mac.split(':').all(|octet| {
                octet.len() == 2 && octet.bytes().all(|byte| byte.is_ascii_hexdigit())
            }))
        .then(|| mac.to_ascii_lowercase())
    })
}

#[cfg(test)]
mod tests;
