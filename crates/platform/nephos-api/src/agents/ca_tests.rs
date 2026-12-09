//! Tests for `RcgenCa`, the panel CA that signs agent CSRs (AD-03).

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use rcgen::{CertificateParams, DistinguishedName, DnType, KeyPair, SanType};
use sha2::{Digest, Sha256};
use time::{Duration, OffsetDateTime};
use x509_parser::{extensions::GeneralName, parse_x509_certificate};

use super::{AgentCa, RcgenCa};

/// Builds a CSR whose subject is CN `evil` with SANs `evil.example.com` and `10.0.0.1`.
/// The issued cert must ignore all of that and be bound to `hostname` only.
fn evil_csr() -> String {
    let key = KeyPair::generate().unwrap();
    let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
    params.distinguished_name = DistinguishedName::new();
    params.distinguished_name.push(DnType::CommonName, "evil");
    params.subject_alt_names = vec![
        SanType::DnsName("evil.example.com".try_into().unwrap()),
        SanType::IpAddress("10.0.0.1".parse().unwrap()),
    ];
    let csr = params.serialize_request(&key).unwrap();
    csr.pem().unwrap()
}

/// Decodes a PEM certificate to DER bytes.
fn pem_to_der(pem: &str) -> Vec<u8> {
    let b64: String = pem
        .lines()
        .filter(|line| !line.starts_with("-----"))
        .collect();
    STANDARD.decode(b64.as_bytes()).unwrap()
}

/// Parses a PEM certificate; `der` must outlive the returned cert.
fn parse_cert<'a>(der: &'a [u8]) -> x509_parser::certificate::X509Certificate<'a> {
    let (_, cert) = parse_x509_certificate(der).unwrap();
    cert
}

#[test]
fn issued_cert_has_only_the_server_hostname() {
    let ca = RcgenCa::generate().unwrap();
    let csr_pem = evil_csr();
    let issued = futures::executor::block_on(ca.sign(&csr_pem, "node-1")).unwrap();

    let der = pem_to_der(&issued.certificate_pem);
    let cert = parse_cert(&der);
    let cn = cert
        .subject()
        .iter_common_name()
        .next()
        .and_then(|a| a.as_str().ok())
        .unwrap();
    assert_eq!(cn, "node-1");

    let san = cert.subject_alternative_name().unwrap().unwrap();
    let dns_sans: Vec<&str> = san
        .value
        .general_names
        .iter()
        .filter_map(|g| match g {
            GeneralName::DNSName(s) => Some(*s),
            _ => None,
        })
        .collect();
    assert_eq!(dns_sans, vec!["node-1"]);
}

#[test]
fn fingerprint_is_sha256_of_der_hex() {
    let ca = RcgenCa::generate().unwrap();
    let csr_pem = evil_csr();
    let issued = futures::executor::block_on(ca.sign(&csr_pem, "node-1")).unwrap();

    let der = pem_to_der(&issued.certificate_pem);
    let cert = parse_cert(&der);
    let digest = Sha256::digest(cert.as_ref());
    let expected: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();

    assert_eq!(issued.fingerprint, expected);
    assert_eq!(issued.fingerprint.len(), 64);
    assert!(
        issued
            .fingerprint
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
    );
}

#[test]
fn issued_cert_chains_to_the_ca_and_is_client_auth_only() {
    let ca = RcgenCa::generate().unwrap();
    let csr_pem = evil_csr();
    let issued = futures::executor::block_on(ca.sign(&csr_pem, "node-1")).unwrap();

    let issued_der = pem_to_der(&issued.certificate_pem);
    let issued_cert = parse_cert(&issued_der);
    let ca_der = pem_to_der(&ca.cert_pem());
    let ca_cert = parse_cert(&ca_der);
    assert!(
        issued_cert
            .verify_signature(Some(ca_cert.public_key()))
            .is_ok()
    );

    let eku = issued_cert.extended_key_usage().unwrap().unwrap();
    assert!(eku.value.client_auth);
    assert!(!eku.value.server_auth);
    assert!(!eku.value.any);
}

#[test]
fn validity_is_one_year() {
    let ca = RcgenCa::generate().unwrap();
    let csr_pem = evil_csr();
    let issued = futures::executor::block_on(ca.sign(&csr_pem, "node-1")).unwrap();

    let der = pem_to_der(&issued.certificate_pem);
    let cert = parse_cert(&der);
    let validity = cert.validity();
    let not_before = validity.not_before.to_datetime();
    let not_after = validity.not_after.to_datetime();
    let span = not_after - not_before;
    assert!(
        span >= Duration::days(364) && span <= Duration::days(366),
        "validity span: {span:?}"
    );
    let now = OffsetDateTime::now_utc();
    assert!(
        not_before <= now,
        "not_before {not_before} is not in the past"
    );
    assert!(not_after > now, "not_after {not_after} is in the past");
}

#[test]
fn issue_server_cert_has_hostname_and_server_auth() {
    let ca = RcgenCa::generate().unwrap();
    let (cert_pem, key_pem) = ca.issue_server_cert("node-1").unwrap();
    assert!(!cert_pem.is_empty());
    assert!(!key_pem.is_empty());

    let der = pem_to_der(&cert_pem);
    let cert = parse_cert(&der);
    let cn = cert
        .subject()
        .iter_common_name()
        .next()
        .and_then(|a| a.as_str().ok())
        .unwrap();
    assert_eq!(cn, "node-1");

    let san = cert.subject_alternative_name().unwrap().unwrap();
    let dns_sans: Vec<&str> = san
        .value
        .general_names
        .iter()
        .filter_map(|g| match g {
            GeneralName::DNSName(s) => Some(*s),
            _ => None,
        })
        .collect();
    assert_eq!(dns_sans, vec!["node-1"]);

    let eku = cert.extended_key_usage().unwrap().unwrap();
    assert!(eku.value.server_auth);
    assert!(!eku.value.client_auth);
}

#[test]
fn issue_server_cert_uses_ip_san_for_ip_host() {
    let ca = RcgenCa::generate().unwrap();
    let (cert_pem, _) = ca.issue_server_cert("10.0.0.1").unwrap();
    let der = pem_to_der(&cert_pem);
    let cert = parse_cert(&der);
    let san = cert.subject_alternative_name().unwrap().unwrap();
    let ip_sans: Vec<String> = san
        .value
        .general_names
        .iter()
        .filter_map(|g| match g {
            GeneralName::IPAddress(bytes) => {
                if bytes.len() == 4 {
                    Some(format!(
                        "{}.{}.{}.{}",
                        bytes[0], bytes[1], bytes[2], bytes[3]
                    ))
                } else {
                    None
                }
            }
            _ => None,
        })
        .collect();
    assert_eq!(ip_sans, vec!["10.0.0.1"]);
}

#[test]
fn garbage_csr_is_an_error() {
    let ca = RcgenCa::generate().unwrap();
    let err = futures::executor::block_on(ca.sign("not a csr at all", "node-1")).unwrap_err();
    assert_eq!(err.0, "invalid CSR");
}

#[test]
fn ca_round_trips_through_pem() {
    let ca = RcgenCa::generate().unwrap();
    let csr_pem = evil_csr();
    let _issued = futures::executor::block_on(ca.sign(&csr_pem, "node-1")).unwrap();

    let reloaded = RcgenCa::from_pem(&ca.cert_pem(), &ca.key_pem()).unwrap();
    let reissued = futures::executor::block_on(reloaded.sign(&csr_pem, "node-1")).unwrap();

    let reissued_der = pem_to_der(&reissued.certificate_pem);
    let reissued_cert = parse_cert(&reissued_der);
    let ca_der = pem_to_der(&ca.cert_pem());
    let ca_cert = parse_cert(&ca_der);
    assert!(
        reissued_cert
            .verify_signature(Some(ca_cert.public_key()))
            .is_ok()
    );
    assert_eq!(reissued.fingerprint.len(), 64);
}
