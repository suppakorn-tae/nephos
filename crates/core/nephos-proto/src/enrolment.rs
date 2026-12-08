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

use std::fmt;

use nephos_core::ResourceId;
use serde::{Deserialize, Serialize};

use crate::error::{ProtocolError, Result};
use crate::version::ProtocolVersion;

/// The agent asks to be enrolled with a single-use token.
///
/// The token is the only secret in this crate, so `Debug` redacts it (see
/// below): a `debug!(?request)` in the panel must not leak a join token into the
/// logs. Nothing else here is secret — the private key never travels.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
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

impl fmt::Debug for EnrolmentRequest {
    /// Redacts the single-use token and abbreviates the CSR, so logging a request
    /// cannot leak the one secret it carries or fill a log with a PEM block.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EnrolmentRequest")
            .field("protocol_version", &self.protocol_version)
            .field("token", &"<redacted>")
            .field("hostname", &self.hostname)
            .field("pve_node", &self.pve_node)
            .field("agent_version", &self.agent_version)
            .field("certificate_signing_request_pem", &"<pem>")
            .finish()
    }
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
    /// (ARC-05: the panel hostname is configuration). Every later request goes here:
    /// an absolute `https` URL with a host, no whitespace and no control characters.
    pub panel_url: String,
    /// The host this identity belongs to (`hosts.id`). The agent stores it and
    /// refuses a `DesiredHostConfig` whose `host_id` differs. Optional so an
    /// agent of this minor still decodes a response from an older panel.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_id: Option<ResourceId>,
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
    /// panel URL is an absolute `https` URL with a host; the certificates
    /// themselves are the panel's (and later issues') responsibility.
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
        require_https_url(&self.panel_url)
    }
}

/// The panel URL becomes a base for every later request and may be written into a
/// systemd unit, so it must be an absolute `https` URL with a non-empty host and
/// no whitespace or control characters (`"https://"`, `"https:///agent"`,
/// `"https://a\nb"` and `"https://host/x y"` are all refused). This is a shape
/// check, not a URL parser: it keeps newline injection and a missing host out.
fn require_https_url(value: &str) -> Result<()> {
    let invalid = || ProtocolError::Invalid {
        field: "panel_url",
        value: value.to_owned(),
    };
    let rest = value.strip_prefix("https://").ok_or_else(invalid)?;
    if rest.is_empty() || value.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(invalid());
    }
    // The authority ends at the first path, query or fragment.
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.is_empty() || authority.starts_with(':') {
        return Err(invalid());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn response(panel_url: &str) -> EnrolmentResponse {
        EnrolmentResponse {
            protocol_version: ProtocolVersion::default(),
            panel_url: panel_url.to_owned(),
            host_id: None,
            client_certificate_pem: "-----BEGIN CERTIFICATE-----\n...\n".to_owned(),
            ca_certificate_pem: "-----BEGIN CERTIFICATE-----\n...\n".to_owned(),
        }
    }

    #[test]
    fn the_panel_url_must_be_an_absolute_https_url() {
        for good in [
            "https://cloud.example.com",
            "https://cloud.example.com/",
            "https://cloud.example.com/agent",
            "https://cloud.example.com:8443/agent?x=1",
            "https://10.10.40.5",
            "https://[2001:db8::1]:8443",
        ] {
            assert!(response(good).validate().is_ok(), "should be valid: {good}");
        }

        // An empty string is caught as a missing field before the shape check.
        assert!(matches!(
            response("").validate(),
            Err(ProtocolError::Empty { field: "panel_url" })
        ));

        for bad in [
            "http://cloud.example.com",
            "https://",
            "https:///agent",
            "https://:8443",
            "https://a\nb",
            "https://evil.example/x y",
            "https://evil.example/\tunit",
            "cloud.example.com",
        ] {
            assert!(
                matches!(
                    response(bad).validate(),
                    Err(ProtocolError::Invalid {
                        field: "panel_url",
                        ..
                    })
                ),
                "should be refused: {bad:?}"
            );
        }
    }

    #[test]
    fn enrolment_fields_must_not_be_empty() {
        let mut request = EnrolmentRequest {
            protocol_version: ProtocolVersion::default(),
            token: "nephos-join-example".to_owned(),
            hostname: "node-1".to_owned(),
            pve_node: "node-1".to_owned(),
            agent_version: "0.0.0".to_owned(),
            certificate_signing_request_pem: "-----BEGIN CERTIFICATE REQUEST-----".to_owned(),
        };
        assert!(request.validate().is_ok());

        request.token.clear();
        assert!(matches!(
            request.validate(),
            Err(ProtocolError::Empty { field: "token" })
        ));
    }

    #[test]
    fn debug_never_prints_the_join_token() {
        let request = EnrolmentRequest {
            protocol_version: ProtocolVersion::default(),
            token: "super-secret-join-token".to_owned(),
            hostname: "node-1".to_owned(),
            pve_node: "node-1".to_owned(),
            agent_version: "0.0.0".to_owned(),
            certificate_signing_request_pem: "-----BEGIN CERTIFICATE REQUEST-----".to_owned(),
        };
        let debug = format!("{request:?}");
        assert!(!debug.contains("super-secret-join-token"), "{debug}");
        assert!(debug.contains("<redacted>"), "{debug}");
        assert!(debug.contains("node-1"), "{debug}");
    }

    #[test]
    fn response_with_host_id_round_trips() {
        let id: ResourceId = "01936f8a-0000-7000-8000-000000000003"
            .parse()
            .expect("fixture UUID");
        let mut response = response("https://cloud.example.com");
        response.host_id = Some(id);
        let bytes = serde_json::to_vec(&response).expect("serialize");
        let decoded: EnrolmentResponse =
            crate::decode(&bytes, ProtocolVersion::default()).expect("decode");
        assert_eq!(decoded, response);
    }

    #[test]
    fn response_without_host_id_still_decodes() {
        let json = r#"{
  "protocol_version": { "major": 1, "minor": 0 },
  "panel_url": "https://cloud.example.com",
  "client_certificate_pem": "CERT",
  "ca_certificate_pem": "CA"
}"#;
        let decoded: EnrolmentResponse =
            crate::decode(json.as_bytes(), ProtocolVersion::default()).expect("decode");
        assert_eq!(decoded.host_id, None);
        // Older agents omit it: serializing again must not reintroduce the key.
        let again = serde_json::to_value(&decoded).expect("serialize");
        assert!(!again.as_object().expect("object").contains_key("host_id"));
    }
}
