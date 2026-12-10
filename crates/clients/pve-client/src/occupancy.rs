//! Read-only cluster-wide VMID occupancy without exposing guest details.

use std::collections::BTreeMap;

use reqwest::header::{AUTHORIZATION, HeaderValue};
use reqwest::{Response, StatusCode, redirect};
use serde::Deserialize;
use serde_json::Value;

use crate::client::PveClient;
use crate::config::{TlsTrust, parse_fingerprint, pinned_tls_config};
use crate::error::{Error, Result};

/// Whether any guest config (VM or container, any pool or node) holds a VMID.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VmidOccupancy {
    /// No guest config holds the VMID.
    Free,
    /// A guest config holds the VMID, including on an offline node.
    Occupied,
}

impl PveClient {
    /// Check whether a VMID in the Nephos range is in use, without exposing guest details (ISO-01).
    /// The result describes the VMID at the time of the check.
    pub async fn vmid_occupancy(&self, vmid: u32) -> Result<VmidOccupancy> {
        self.config.guard.check_vmid(vmid)?;
        let cluster = self.cluster_status().await.map_err(redact_response)?;
        if !cluster.quorate {
            return Err(Error::Decode("cluster lacks quorum".into()));
        }

        // nextid checks the cluster's guest IDs independently of VM.Audit.
        let requested = vmid.to_string();
        let response = self.nextid_response(&requested).await?;
        match response.status() {
            StatusCode::OK => {
                let body = response.bytes().await?;
                if nextid_object(&body).is_none() {
                    return Err(invalid_response());
                }
                let envelope: NextIdSuccess =
                    serde_json::from_slice(&body).map_err(|_| invalid_response())?;
                if !envelope.errors.is_empty() {
                    return Err(invalid_response());
                }
                let data = envelope.data;
                if data.as_u64() == Some(u64::from(vmid))
                    || data.as_str() == Some(requested.as_str())
                {
                    return Ok(VmidOccupancy::Free);
                }
                Err(Error::Decode(
                    "nextid did not return the requested VMID".into(),
                ))
            }
            StatusCode::BAD_REQUEST => {
                let body = response.bytes().await?;
                if nextid_object(&body).is_some_and(|object| object["errors"].is_object())
                    && serde_json::from_slice::<NextIdConflict>(&body)
                        .is_ok_and(|envelope| envelope.matches_vmid(vmid))
                {
                    return Ok(VmidOccupancy::Occupied);
                }
                Err(occupancy_api_error(400))
            }
            status => Err(occupancy_api_error(status.as_u16())),
        }
    }

    // The shared transport unwraps successful data and flattens errors. This
    // lookup needs the original envelope and uses the same request safeguards.
    async fn nextid_response(&self, vmid: &str) -> Result<Response> {
        let config = &self.config;
        let mut url = config.base_url.clone();
        url.path_segments_mut()
            .map_err(|()| Error::Config("base URL cannot carry a path".into()))?
            .pop_if_empty()
            .extend(["api2", "json", "cluster", "nextid"]);

        let mut auth = HeaderValue::from_str(&format!(
            "PVEAPIToken={}={}",
            config.token_id,
            config.token_secret.expose()
        ))
        .map_err(|_| Error::Config("token contains invalid characters".into()))?;
        auth.set_sensitive(true);

        let mut builder = reqwest::Client::builder()
            .timeout(config.request_timeout)
            .user_agent("nephos-pve-client")
            .redirect(redirect::Policy::none())
            .no_proxy();
        match &config.trust {
            TlsTrust::System => {}
            TlsTrust::CaPem(pem) => {
                let certs = reqwest::Certificate::from_pem_bundle(pem)
                    .map_err(|e| Error::Config(format!("CA certificate: {e}")))?;
                for cert in certs {
                    builder = builder.add_root_certificate(cert);
                }
            }
            TlsTrust::Fingerprint(fp) => {
                builder = builder.use_preconfigured_tls(pinned_tls_config(parse_fingerprint(fp)?)?);
            }
        }
        Ok(builder
            .build()?
            .get(url)
            .header(AUTHORIZATION, auth)
            .query(&[("vmid", vmid)])
            .send()
            .await?)
    }
}

// Check shape before decoding the original bytes so the typed decoder can
// still reject duplicate fields, which a Value would collapse.
fn nextid_object(body: &[u8]) -> Option<Value> {
    serde_json::from_slice::<Value>(body)
        .ok()
        .filter(Value::is_object)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NextIdSuccess {
    data: Value,
    #[serde(default)]
    errors: BTreeMap<String, Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NextIdConflict {
    #[serde(rename = "data")]
    _data: (),
    message: String,
    errors: NextIdFieldErrors,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NextIdFieldErrors {
    vmid: String,
}

impl NextIdConflict {
    fn matches_vmid(&self, vmid: u32) -> bool {
        // Both nextid implementations use raise_param_exc with a vmid field.
        // https://github.com/proxmox/pve-manager/blob/41d80bf23787cfff8b234f8d9ce0c9b42a67dff2/PVE/API2/Cluster.pm#L1031-L1040
        // https://github.com/proxmox/pve-manager/blob/41abdcc76b1e47bcddc85615cff25c6911f7a94e/PVE/API2/Cluster.pm#L1071-L1080
        self.message.trim_end() == "Parameter verification failed."
            && (self.errors.vmid == format!("VM {vmid} already exists")
                || self.errors.vmid == format!("guest ID {vmid} is already in use"))
    }
}

fn invalid_response() -> Error {
    Error::Decode("invalid VMID occupancy response".into())
}

fn occupancy_api_error(status: u16) -> Error {
    Error::Api {
        status,
        message: "VMID occupancy request failed".into(),
    }
}

fn redact_response(error: Error) -> Error {
    // API and deserialization errors can contain server-provided guest details.
    match error {
        Error::Api { status, .. } => occupancy_api_error(status),
        Error::Decode(_) => invalid_response(),
        other => other,
    }
}
