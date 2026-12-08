//! VPC gateway containers: dnsmasq reservations, DNS and MTU, written via `pct exec` (NET-11, AD-06).

mod pct;
mod render;

use nephos_proto::{ConfigSection, GatewayConfig};
use thiserror::Error;
use tracing::info;

use crate::dataplane::{DataPlane, DataPlaneError};

pub use pct::{Pct, RealPct};
pub use render::{CONFIG_PATH, render_dnsmasq};

/// A gateway step failed.
#[derive(Debug, Error)]
pub enum GatewayError {
    /// The config holds a value that must not reach a dnsmasq file.
    #[error("invalid gateway config: {0}")]
    Invalid(String),
    /// `pct` could not be run.
    #[error("pct exec in container {vmid}: {source}")]
    Spawn {
        /// The container.
        vmid: u32,
        /// The OS error.
        source: std::io::Error,
    },
    /// A command inside the container exited non-zero.
    #[error("container {vmid}: `{step}` failed")]
    Failed {
        /// The container.
        vmid: u32,
        /// What was being done.
        step: &'static str,
    },
    /// The stored gateway section is not readable.
    #[error("stored gateway section: {0}")]
    Stored(#[from] serde_json::Error),
}

/// The dnsmasq file currently in the container, if any.
fn read_config(pct: &dyn Pct, vmid: u32) -> Result<Option<String>, GatewayError> {
    pct.exec(vmid, &["cat", CONFIG_PATH], None)
}

/// Whether the container already has exactly the config `gateway` asks for.
pub fn in_place(pct: &dyn Pct, gateway: &GatewayConfig) -> Result<bool, GatewayError> {
    let wanted = render_dnsmasq(gateway)?;
    Ok(read_config(pct, gateway.ct_vmid)?.as_deref() == Some(wanted.as_str()))
}

/// Writes the config and reloads dnsmasq, only when the container differs. Returns
/// whether anything changed, so a second call is a no-op (ARC-03).
pub fn apply_gateway(pct: &dyn Pct, gateway: &GatewayConfig) -> Result<bool, GatewayError> {
    let vmid = gateway.ct_vmid;
    let wanted = render_dnsmasq(gateway)?;
    if read_config(pct, vmid)?.as_deref() == Some(wanted.as_str()) {
        return Ok(false);
    }
    // Fixed script: the rendered text travels on stdin, never in the command line.
    let script = format!("cat > {CONFIG_PATH}.tmp && mv {CONFIG_PATH}.tmp {CONFIG_PATH}");
    pct.exec(vmid, &["sh", "-c", &script], Some(wanted.as_bytes()))?
        .ok_or(GatewayError::Failed {
            vmid,
            step: "write dnsmasq config",
        })?;
    pct.exec(vmid, &["systemctl", "restart", "dnsmasq"], None)?
        .ok_or(GatewayError::Failed {
            vmid,
            step: "restart dnsmasq",
        })?;
    info!(vmid, "gateway dnsmasq config updated");
    Ok(true)
}

/// A data plane that sends the `Gateways` section into the containers and leaves
/// every other section to `inner`.
///
/// `current` asks the containers, not the stored file, so a gateway that was
/// rebuilt empty on this host shows up as a change and is configured again
/// from the stored config (NET-11).
pub struct GatewayPlane<D, P> {
    inner: D,
    pct: P,
}

impl<D, P> GatewayPlane<D, P> {
    /// Wraps `inner`, using `pct` for the gateway containers.
    pub fn new(inner: D, pct: P) -> Self {
        Self { inner, pct }
    }
}

fn parse(text: &str) -> Result<Vec<GatewayConfig>, GatewayError> {
    Ok(serde_json::from_str(text)?)
}

impl<D: DataPlane, P: Pct> DataPlane for GatewayPlane<D, P> {
    fn current(&self, section: ConfigSection) -> Result<Option<String>, DataPlaneError> {
        let stored = self.inner.current(section)?;
        if section != ConfigSection::Gateways {
            return Ok(stored);
        }
        let Some(text) = stored else { return Ok(None) };
        for gateway in parse(&text)? {
            if !in_place(&self.pct, &gateway)? {
                return Ok(None);
            }
        }
        Ok(Some(text))
    }

    fn apply(&self, section: ConfigSection, rendered: &str) -> Result<(), DataPlaneError> {
        if section == ConfigSection::Gateways {
            // Try every gateway; one broken container must not hide the others.
            let mut first_error = None;
            for gateway in parse(rendered)? {
                if let Err(error) = apply_gateway(&self.pct, &gateway) {
                    first_error.get_or_insert(error);
                }
            }
            if let Some(error) = first_error {
                return Err(error.into());
            }
        }
        self.inner.apply(section, rendered)
    }
}

#[cfg(test)]
mod tests;
