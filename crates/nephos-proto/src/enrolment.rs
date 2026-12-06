//! Enrolment: the one-time `nephos-node join <token>` handshake (AD-03).
//!
//! The admin creates a single-use token (`agent_enrolment_tokens`, valid for
//! 15 minutes); the agent posts it once and gets a client certificate signed by
//! the panel's own CA plus the panel URL it should talk to from then on.
//!
//! The CA and certificate machinery belongs to the panel and the agent, not to
//! this crate: these are only the bodies that travel. Both messages carry
//! [`protocol_version`](EnrolmentRequest::protocol_version) like every other
//! message, so an old agent and a new panel can agree before any secret is sent.

use serde::{Deserialize, Serialize};

use crate::error::{ProtocolError, Result};
use crate::version::ProtocolVersion;

/// The agent asks to be enrolled with a single-use token.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnrolmentRequest {
    /// Version of the protocol this message is written in.
    pub protocol_version: ProtocolVersion,
    /// The single-use, 15-minute token the admin gave out (`agent_enrolment_tokens`).
    /// The panel stores only its hash, so this is the only time it travels.
    pub token: String,
    /// The host name the agent presents, as it appears in `hosts.name` (e.g. `node-1`).
    /// The panel refuses a name that is already enrolled with a different fingerprint.
    pub hostname: String,
    /// The Proxmox node name, as in `hosts.pve_node`.
    pub pve_node: String,
    /// The agent's build version, for troubleshooting and for the panel's host list.
    pub agent_version: String,
    /// A PEM-encoded PKCS#10 certificate signing request. The agent generates the
    /// key pair and keeps the private half local, so the panel never sees a key
    /// it could impersonate the host with (AD-03: no root credentials on the panel).
    pub certificate_signing_request_pem: String,
}

impl EnrolmentRequest {
    /// Checks the strings this crate can judge. The panel still validates the
    /// token, its expiry and the CSR against its CA; this does not.
    pub fn validate(&self) -> Result<()> {
        for (field, value) in [
            ("token", &self.token),
            ("hostname", &self.hostname),
            ("pve_node", &self.pve_node),
            ("agent_version", &self.agent_version),
            (
                "certificate_signing_request_pem",
                &self.certificate_signing_request_pem,
            ),
        ] {
            if value.trim().is_empty() {
                return Err(ProtocolError::Empty { field });
            }
        }
        Ok(())
    }
}

/// The panel accepted the token: here is your identity and where to work from now on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnrolmentResponse {
    /// Version of the protocol this message is written in.
    pub protocol_version: ProtocolVersion,
    /// Base URL of the panel's agent API, e.g. `https://cloud.example.com`
    /// (ARC-05: the panel hostname is configuration). Every later request goes here.
    pub panel_url: String,
    /// The PEM client certificate the panel CA issued for the CSR: this is the
    /// host's identity from now on, recorded as `hosts.agent_cert_fingerprint`.
    pub client_certificate_pem: String,
    /// PEM bundle the agent must trust for the panel: the panel CA and any
    /// intermediates. Sent on every request as a client certificate, and used to
    /// verify the panel in return (mutual TLS).
    pub ca_certificate_pem: String,
}

impl EnrolmentResponse {
    /// Checks that the strings that must be present are present and that the
    /// panel URL is an absolute `https` URL; the certificates themselves are the
    /// panel's (and later issues') responsibility.
    pub fn validate(&self) -> Result<()> {
        for (field, value) in [
            ("panel_url", &self.panel_url),
            ("client_certificate_pem", &self.client_certificate_pem),
            ("ca_certificate_pem", &self.ca_certificate_pem),
        ] {
            if value.trim().is_empty() {
                return Err(ProtocolError::Empty { field });
            }
        }
        if !self.panel_url.starts_with("https://") {
            return Err(ProtocolError::Invalid {
                field: "panel_url",
                value: self.panel_url.clone(),
            });
        }
        Ok(())
    }
}
