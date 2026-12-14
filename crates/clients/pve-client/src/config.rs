//! Client configuration and TLS trust (system roots, a pinned CA, or a pinned
//! certificate fingerprint).

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, WebPkiSupportedAlgorithms};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use sha2::{Digest, Sha256};
use url::Url;

use crate::error::{Error, Result};
use crate::guard::Guard;

/// A token secret that never shows up in logs or `Debug` output.
#[derive(Clone)]
pub struct Secret(String);

impl Secret {
    /// Wrap a secret.
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub(crate) fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(***)")
    }
}

/// How the client decides to trust the Proxmox server certificate.
#[derive(Debug, Clone, Default)]
pub enum TlsTrust {
    /// The operating system's trusted roots (a certificate from a public CA).
    #[default]
    System,
    /// Trust this CA (PEM, one or more certificates) in addition to the system roots.
    CaPem(Vec<u8>),
    /// Accept exactly the server certificate with this SHA-256 fingerprint
    /// (hex, with or without colons; the format Proxmox shows). The chain, name
    /// and expiry are not checked: the pin is the trust.
    Fingerprint(String),
}

/// Everything the client needs.
#[derive(Debug, Clone)]
pub struct Config {
    /// Base URL of the Proxmox API, e.g. `https://node-1.example.com:8006`.
    pub base_url: Url,
    /// Token ID, `user@realm!name`, e.g. `nephos@pve!panel`.
    pub token_id: String,
    /// Token secret (UUID).
    pub token_secret: Secret,
    /// Server certificate trust.
    pub trust: TlsTrust,
    /// The isolation guard rules.
    pub guard: Guard,
    /// Per-request timeout.
    pub request_timeout: Duration,
    /// Delay between task status polls.
    pub task_poll_interval: Duration,
    pub(crate) require_write_quorum: bool,
    pub(crate) recovery: Option<(String, Secret)>,
}

impl Config {
    /// A config with default guard, system trust and sensible timeouts.
    pub fn new(
        base_url: &str,
        token_id: impl Into<String>,
        token_secret: impl Into<String>,
    ) -> Result<Self> {
        let base_url = Url::parse(base_url).map_err(|e| Error::Config(format!("base URL: {e}")))?;
        let token_id = token_id.into();
        if !matches!(base_url.scheme(), "http" | "https") || base_url.host().is_none() {
            return Err(Error::Config(
                "base URL must be http(s)://host[:port]".into(),
            ));
        }
        if base_url.scheme() == "http" && !is_loopback(&base_url) {
            return Err(Error::Config(
                "http:// is only allowed for loopback hosts; use https://".into(),
            ));
        }
        if !valid_token_id(&token_id) {
            return Err(Error::Config(
                "token ID must look like user@realm!name".into(),
            ));
        }
        Ok(Self {
            base_url,
            token_id,
            token_secret: Secret::new(token_secret),
            trust: TlsTrust::System,
            guard: Guard::default(),
            request_timeout: Duration::from_secs(30),
            task_poll_interval: Duration::from_secs(1),
            require_write_quorum: false,
            recovery: None,
        })
    }
    /// Configure a separate token for guarded lifecycle cleanup.
    pub fn with_recovery_token(
        mut self,
        token_id: impl Into<String>,
        token_secret: impl Into<String>,
    ) -> Result<Self> {
        let token_id = token_id.into();
        let token_secret = token_secret.into();
        if !valid_token_id(&token_id) || token_id == self.token_id {
            return Err(Error::Config(
                "recovery token must have its own user@realm!name ID".into(),
            ));
        }
        if token_secret.is_empty() {
            return Err(Error::Config("recovery token secret is empty".into()));
        }
        self.recovery = Some((token_id, Secret::new(token_secret)));
        Ok(self)
    }

    /// Load a recovery token from the worker environment. Both variables must
    /// be present when enabling recovery.
    pub fn with_recovery_from_env(self) -> Result<Self> {
        use std::env::VarError::NotPresent;
        match (
            std::env::var("NEPHOS_PVE_RECOVERY_TOKEN_ID"),
            std::env::var("NEPHOS_PVE_RECOVERY_TOKEN_SECRET"),
        ) {
            (Err(NotPresent), Err(NotPresent)) => Ok(self),
            (Ok(id), Ok(secret)) => self.with_recovery_token(id, secret),
            _ => Err(Error::Config(
                "set both NEPHOS_PVE_RECOVERY_TOKEN_ID and NEPHOS_PVE_RECOVERY_TOKEN_SECRET".into(),
            )),
        }
    }
}

fn is_loopback(url: &Url) -> bool {
    match url.host() {
        Some(url::Host::Domain(d)) => d.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

fn valid_token_id(id: &str) -> bool {
    let Some((user, name)) = id.split_once('!') else {
        return false;
    };
    user.contains('@')
        && !user.starts_with('@')
        && !user.ends_with('@')
        && !name.is_empty()
        && !id
            .chars()
            .any(|c| c.is_whitespace() || c == '=' || c.is_control())
}

/// Parse a SHA-256 fingerprint: 64 hex digits, optionally separated by `:`.
pub(crate) fn parse_fingerprint(text: &str) -> Result<[u8; 32]> {
    let hex: Vec<u8> = text.bytes().filter(|b| *b != b':').collect();
    let bad = || Error::Config("fingerprint must be 64 hex digits (SHA-256)".into());
    if hex.len() != 64 {
        return Err(bad());
    }
    let nibble = |b: u8| -> Result<u8> {
        match b {
            b'0'..=b'9' => Ok(b - b'0'),
            b'a'..=b'f' => Ok(b - b'a' + 10),
            b'A'..=b'F' => Ok(b - b'A' + 10),
            _ => Err(bad()),
        }
    };
    let mut out = [0u8; 32];
    for (i, pair) in hex.chunks(2).enumerate() {
        out[i] = nibble(pair[0])? << 4 | nibble(pair[1])?;
    }
    Ok(out)
}

/// Accepts one certificate, identified by its SHA-256 fingerprint.
#[derive(Debug)]
pub(crate) struct PinVerifier {
    pin: [u8; 32],
    algorithms: WebPkiSupportedAlgorithms,
}

impl PinVerifier {
    pub(crate) fn new(pin: [u8; 32]) -> Self {
        let provider = rustls::crypto::aws_lc_rs::default_provider();
        Self {
            pin,
            algorithms: provider.signature_verification_algorithms,
        }
    }
}

impl ServerCertVerifier for PinVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        let seen: [u8; 32] = Sha256::digest(end_entity.as_ref()).into();
        if seen == self.pin {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General(
                "server certificate does not match the pinned fingerprint".into(),
            ))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}

/// A rustls config that only trusts the pinned certificate.
pub(crate) fn pinned_tls_config(pin: [u8; 32]) -> Result<rustls::ClientConfig> {
    let provider: Arc<CryptoProvider> = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| Error::Config(format!("TLS: {e}")))?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(PinVerifier::new(pin)))
        .with_no_client_auth();
    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;

    const FP: &str = "AB:CD:EF:01:23:45:67:89:AB:CD:EF:01:23:45:67:89:AB:CD:EF:01:23:45:67:89:AB:CD:EF:01:23:45:67:89";

    #[test]
    fn fingerprint_parses_with_and_without_colons() {
        let a = parse_fingerprint(FP).unwrap();
        let b = parse_fingerprint(&FP.replace(':', "").to_lowercase()).unwrap();
        assert_eq!(a, b);
        assert_eq!(a[0], 0xab);
        assert!(parse_fingerprint("abcd").is_err());
        assert!(parse_fingerprint(&"zz".repeat(32)).is_err());
    }

    #[test]
    fn pin_verifier_accepts_only_the_pinned_certificate() {
        let cert = CertificateDer::from(b"not really a certificate".to_vec());
        let pin: [u8; 32] = Sha256::digest(cert.as_ref()).into();
        let name = ServerName::try_from("node-1.example.com").unwrap();
        let now = UnixTime::now();

        let good = PinVerifier::new(pin);
        assert!(good.verify_server_cert(&cert, &[], &name, &[], now).is_ok());

        let other = CertificateDer::from(b"another certificate".to_vec());
        assert!(
            good.verify_server_cert(&other, &[], &name, &[], now)
                .is_err()
        );
        let wrong = PinVerifier::new([0; 32]);
        assert!(
            wrong
                .verify_server_cert(&cert, &[], &name, &[], now)
                .is_err()
        );
    }

    #[test]
    fn config_validates_inputs_and_hides_the_secret() {
        assert!(Config::new("ftp://x", "nephos@pve!panel", "s").is_err());
        assert!(Config::new("http://node-1:8006", "nephos@pve!panel", "s").is_err());
        assert!(Config::new("http://10.0.0.1:8006", "nephos@pve!panel", "s").is_err());
        assert!(Config::new("http://127.0.0.1:8006", "nephos@pve!panel", "s").is_ok());
        assert!(Config::new("http://[::1]:8006", "nephos@pve!panel", "s").is_ok());
        assert!(Config::new("https://node-1:8006", "nephos", "s").is_err());
        assert!(Config::new("https://node-1:8006", "nephos@pve!pa=nel", "s").is_err());
        let cfg = Config::new("https://node-1:8006", "nephos@pve!panel", "super-secret").unwrap();
        assert!(!format!("{cfg:?}").contains("super-secret"));
    }
}
