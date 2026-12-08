//! First-run enrolment: generate a key and CSR, redeem the one-time token, store the identity.

use anyhow::{Context as _, bail};
use nephos_proto::{EnrolmentRequest, EnrolmentResponse, MessageRejected, PROTOCOL_VERSION};

use crate::panel::ENROL_PATH;
use crate::state::StateDir;

/// What the operator gives the agent to join the panel.
pub struct EnrolParams {
    /// Base URL of the panel, `https://...`.
    pub panel_url: String,
    /// The single-use token from the panel.
    pub token: String,
    /// Host name as in `hosts.name`.
    pub hostname: String,
    /// Proxmox node name as in `hosts.pve_node`.
    pub pve_node: String,
    /// Extra CA bundle to trust for the enrolment call only (private panel CA).
    pub ca_pem: Option<Vec<u8>>,
}

/// Refuses a panel URL that is not `https://`, so the one-time token never travels in cleartext.
pub fn require_https(panel_url: &str) -> anyhow::Result<()> {
    if panel_url.starts_with("https://") {
        Ok(())
    } else {
        bail!("the panel URL must start with https:// (got {panel_url:?})")
    }
}

/// A fresh private key (PEM) and the CSR (PEM) for `hostname`. The key never leaves the host.
pub fn generate_key_and_csr(hostname: &str) -> anyhow::Result<(String, String)> {
    let key = rcgen::KeyPair::generate().context("generate key pair")?;
    let params =
        rcgen::CertificateParams::new(vec![hostname.to_owned()]).context("certificate params")?;
    let csr = params.serialize_request(&key).context("build CSR")?;
    Ok((key.serialize_pem(), csr.pem().context("encode CSR")?))
}

/// Redeems the token and writes the identity into `state`. Does nothing if already enrolled.
pub async fn enrol(state: &StateDir, params: &EnrolParams) -> anyhow::Result<()> {
    if state.is_enrolled() {
        tracing::info!("already enrolled; nothing to do");
        return Ok(());
    }
    require_https(&params.panel_url)?;
    let (key_pem, csr_pem) = generate_key_and_csr(&params.hostname)?;
    let request = EnrolmentRequest {
        protocol_version: PROTOCOL_VERSION,
        token: params.token.clone(),
        hostname: params.hostname.clone(),
        pve_node: params.pve_node.clone(),
        agent_version: env!("CARGO_PKG_VERSION").to_owned(),
        certificate_signing_request_pem: csr_pem,
    };
    request.validate()?;

    let mut builder = reqwest::Client::builder()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(30));
    if let Some(ca) = &params.ca_pem {
        // With `--ca-file`, trust only that file. Without it the system roots are used.
        builder = builder.tls_certs_only(reqwest::Certificate::from_pem_bundle(ca)?);
    }
    let url = format!("{}{ENROL_PATH}", params.panel_url.trim_end_matches('/'));
    let response = builder
        .build()?
        .post(url)
        .json(&request)
        .send()
        .await
        .context("reach the panel")?;
    let status = response.status();
    let body = response.bytes().await.context("read the answer")?;
    if !status.is_success() {
        match serde_json::from_slice::<MessageRejected>(&body) {
            Ok(rejected) => bail!("panel refused enrolment ({status}): {}", rejected.detail),
            Err(_) => bail!(
                "panel refused enrolment ({status}): {}",
                String::from_utf8_lossy(&body)
            ),
        }
    }
    let response: EnrolmentResponse = nephos_proto::decode(&body, PROTOCOL_VERSION)
        .map_err(|rejected| anyhow::anyhow!("unreadable answer: {}", rejected.detail))?;
    response.validate()?;
    state.save_enrolment(&response, &key_pem)?;
    tracing::info!(panel = %response.panel_url, "enrolled");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_https_panel_urls_are_accepted() {
        assert!(require_https("https://cloud.example.com").is_ok());
        for bad in [
            "http://cloud.example.com",
            "cloud.example.com",
            "ftp://x",
            "",
        ] {
            assert!(require_https(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_csr_is_pem_and_the_key_stays_separate() {
        let (key, csr) = generate_key_and_csr("node-1").unwrap();
        assert!(key.contains("PRIVATE KEY"));
        assert!(csr.contains("CERTIFICATE REQUEST"));
        assert!(!csr.contains("PRIVATE KEY"));
    }
}
