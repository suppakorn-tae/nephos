//! The panel CA that signs agent client certificates (AD-03).

use async_trait::async_trait;
use rcgen::{
    BasicConstraints, CertificateParams, CertificateSigningRequestParams, DistinguishedName,
    DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair, KeyUsagePurpose,
};
use sha2::{Digest, Sha256};
use time::{Duration, OffsetDateTime};

use super::{AgentCa, CaError, IssuedCertificate};

/// The panel CA that signs agent client certificates.
pub struct RcgenCa {
    cert_pem: String,
    key_pem: String,
    issuer: Issuer<'static, KeyPair>,
}

impl RcgenCa {
    /// A new self-signed CA: CN "Nephos agent CA", EC P-256, valid 10 years,
    /// `is_ca = Ca::Constrained(0)`.
    pub fn generate() -> Result<Self, CaError> {
        let not_before = OffsetDateTime::now_utc();
        let not_after = not_before
            .checked_add(Duration::days(10 * 365))
            .ok_or_else(|| CaError("failed to compute CA validity".into()))?;

        let mut params = CertificateParams::new(Vec::new())
            .map_err(|_| CaError("failed to build CA certificate params".into()))?;
        params
            .distinguished_name
            .push(DnType::CommonName, "Nephos agent CA");
        params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
        params.key_usages = vec![
            KeyUsagePurpose::DigitalSignature,
            KeyUsagePurpose::KeyCertSign,
            KeyUsagePurpose::CrlSign,
        ];
        params.not_before = not_before;
        params.not_after = not_after;

        let key_pair =
            KeyPair::generate().map_err(|_| CaError("failed to generate CA key pair".into()))?;
        let key_pem = key_pair.serialize_pem();
        let cert = params
            .self_signed(&key_pair)
            .map_err(|_| CaError("failed to self-sign CA certificate".into()))?;
        let cert_pem = cert.pem();
        let issuer = Issuer::new(params, key_pair);

        Ok(Self {
            cert_pem,
            key_pem,
            issuer,
        })
    }

    /// Loads a CA from its PEM cert and PEM private key.
    pub fn from_pem(cert_pem: &str, key_pem: &str) -> Result<Self, CaError> {
        let key_pair =
            KeyPair::from_pem(key_pem).map_err(|_| CaError("invalid CA private key".into()))?;
        let issuer = Issuer::from_ca_cert_pem(cert_pem, key_pair)
            .map_err(|_| CaError("invalid CA certificate".into()))?;
        Ok(Self {
            cert_pem: cert_pem.to_owned(),
            key_pem: key_pem.to_owned(),
            issuer,
        })
    }

    /// The CA cert as PEM (for storage and for `ca_certificate_pem`).
    pub fn cert_pem(&self) -> String {
        self.cert_pem.clone()
    }

    /// The CA private key as PEM (for storage only; never logged).
    pub fn key_pem(&self) -> String {
        self.key_pem.clone()
    }
}

#[async_trait]
impl AgentCa for RcgenCa {
    async fn sign(&self, csr_pem: &str, hostname: &str) -> Result<IssuedCertificate, CaError> {
        let csr_params = CertificateSigningRequestParams::from_pem(csr_pem)
            .map_err(|_| CaError("invalid CSR".into()))?;

        let now = OffsetDateTime::now_utc();
        let not_before = now
            .checked_sub(Duration::minutes(5))
            .ok_or_else(|| CaError("failed to compute validity".into()))?;
        let not_after = now
            .checked_add(Duration::days(365))
            .ok_or_else(|| CaError("failed to compute validity".into()))?;

        let mut params = CertificateParams::new(vec![hostname.to_owned()])
            .map_err(|_| CaError("invalid hostname".into()))?;
        // Ignore the CSR's subject and SANs: the issued cert is bound to `hostname` only.
        params.distinguished_name = DistinguishedName::new();
        params.distinguished_name.push(DnType::CommonName, hostname);
        params.is_ca = IsCa::NoCa;
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
        params.not_before = not_before;
        params.not_after = not_after;
        params.use_authority_key_identifier_extension = true;

        let cert = params
            .signed_by(&csr_params.public_key, &self.issuer)
            .map_err(|_| CaError("failed to sign certificate".into()))?;

        let der = cert.der().to_vec();
        let digest = Sha256::digest(&der);
        let fingerprint: String = digest
            .as_slice()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        assert!(!fingerprint.is_empty());

        Ok(IssuedCertificate {
            certificate_pem: cert.pem(),
            ca_certificate_pem: self.cert_pem.clone(),
            fingerprint,
        })
    }
}
