//! VPC gateway containers: dnsmasq reservations, DNS and MTU, written via `pct exec` (NET-11, AD-06).

mod cloudflared;
mod install;
mod pct;
mod render;
mod tailscale;
mod tunnel;

use std::path::{Path, PathBuf};

use nephos_proto::{ConfigSection, DesiredHostConfig, GatewayConfig};
use thiserror::Error;
use tracing::{info, warn};

use crate::dataplane::{DataPlane, DataPlaneError};
use crate::host::{Host, RealHost};

pub use pct::{Output, Pct, RealPct};
pub use render::{CONFIG_PATH, render_dnsmasq};

/// Lowest VMID Nephos may touch (same floor as `pve_client::guard::MIN_VMID_FLOOR`;
/// duplicated because this crate does not depend on `pve-client`).
pub const MIN_VMID_FLOOR: u32 = 10_000;

/// Temp file for the write-test-move sequence; a dot-file, which dnsmasq ignores.
const TMP_PATH: &str = "/etc/dnsmasq.d/.nephos.conf.tmp";

/// The Proxmox tag that marks a container as Nephos-owned.
pub const MANAGED_TAG: &str = "nephos-managed";

/// A gateway step failed.
#[derive(Debug, Error)]
pub enum GatewayError {
    /// The config holds a value that must not reach a dnsmasq file.
    #[error("invalid gateway config: {0}")]
    Invalid(String),
    /// The isolation guard refused the container (ISO-01/02).
    #[error("container {vmid} refused: {reason}")]
    Refused {
        /// The container.
        vmid: u32,
        /// Why.
        reason: &'static str,
    },
    /// `pct` could not be run.
    #[error("pct {what}: {source}")]
    Spawn {
        /// The command.
        what: String,
        /// The OS error.
        source: std::io::Error,
    },
    /// `pct` did not finish in time and was killed.
    #[error("pct {what}: timed out")]
    Timeout {
        /// The command.
        what: String,
    },
    /// A command inside the container exited non-zero.
    #[error("container {vmid}: `{step}` failed: {stderr}")]
    Failed {
        /// The container.
        vmid: u32,
        /// What was being done.
        step: &'static str,
        /// What the command wrote to stderr.
        stderr: String,
    },
    /// A host command (`apt-get`, `lxc-info`) could not be run or exited unsuccessfully.
    #[error("host command failed: {0}")]
    Host(#[from] crate::host::HostError),
    /// The package download directory under the state directory could not be used.
    #[error("package dir {path}: {source}")]
    PackageDir {
        /// The directory.
        path: PathBuf,
        /// The OS error.
        source: std::io::Error,
    },
    /// The stored gateway section is not readable.
    #[error("stored gateway section: {0}")]
    Stored(#[from] serde_json::Error),
    /// Several gateways failed; the rest were still configured.
    #[error("{0}")]
    Several(String),
}

fn exec(
    pct: &dyn Pct,
    vmid: u32,
    argv: &[&str],
    stdin: Option<&[u8]>,
) -> Result<Output, GatewayError> {
    let vmid_text = vmid.to_string();
    let mut args = vec!["exec", vmid_text.as_str(), "--"];
    args.extend_from_slice(argv);
    pct.run(&args, stdin)
}

fn exec_ok(
    pct: &dyn Pct,
    vmid: u32,
    step: &'static str,
    argv: &[&str],
    stdin: Option<&[u8]>,
) -> Result<String, GatewayError> {
    let out = exec(pct, vmid, argv, stdin)?;
    if out.success {
        Ok(out.stdout)
    } else {
        Err(GatewayError::Failed {
            vmid,
            step,
            stderr: out.stderr.trim().to_owned(),
        })
    }
}

/// The isolation guard: the VMID is above the floor and the container carries the
/// exact `nephos-managed` tag. Runs before anything is executed in the container.
fn guard(pct: &dyn Pct, gateway: &GatewayConfig) -> Result<(), GatewayError> {
    let vmid = gateway.ct_vmid;
    if vmid < MIN_VMID_FLOOR {
        return Err(GatewayError::Refused {
            vmid,
            reason: "below the Nephos VMID floor",
        });
    }
    let out = pct.run(&["config", &vmid.to_string()], None)?;
    if !out.success {
        return Err(GatewayError::Refused {
            vmid,
            reason: "container not found",
        });
    }
    let mut tags = out
        .stdout
        .lines()
        .filter_map(|line| line.strip_prefix("tags:"))
        .flat_map(|tags| tags.split([';', ',', ' ']));
    if !tags.clone().any(|tag| tag == MANAGED_TAG) {
        return Err(GatewayError::Refused {
            vmid,
            reason: "not tagged nephos-managed",
        });
    }
    if gateway.tailscale.is_some() && !tags.any(|tag| tag == "gateway") {
        return Err(GatewayError::Refused {
            vmid,
            reason: "missing the gateway tag required for Tailscale",
        });
    }
    Ok(())
}

fn dnsmasq_active(pct: &dyn Pct, vmid: u32) -> Result<bool, GatewayError> {
    Ok(exec(
        pct,
        vmid,
        &["systemctl", "is-active", "--quiet", "dnsmasq"],
        None,
    )?
    .success)
}

fn file_matches(pct: &dyn Pct, vmid: u32, wanted: &str) -> Result<bool, GatewayError> {
    let out = exec(pct, vmid, &["cat", CONFIG_PATH], None)?;
    Ok(out.success && out.stdout == wanted)
}

/// Whether the container has exactly the config `gateway` asks for and dnsmasq runs.
pub fn in_place(pct: &dyn Pct, gateway: &GatewayConfig) -> Result<bool, GatewayError> {
    let vmid = gateway.ct_vmid;
    guard(pct, gateway)?;
    let wanted = render_dnsmasq(gateway)?;
    Ok(file_matches(pct, vmid, &wanted)?
        && dnsmasq_active(pct, vmid)?
        && cloudflared::installed(pct, vmid)?
        && tunnel::in_place(pct, vmid, gateway.tunnel.as_ref())?
        && tailscale::in_place(pct, vmid, gateway.tailscale.as_ref())?)
}

/// Brings the container to the config, only as far as it differs: installs dnsmasq
/// when the stock gateway lacks it (the host downloads it; the gateway may have no
/// internet), writes (checked with `dnsmasq --test` before the move) and restarts
/// dnsmasq. A matching file with a stopped dnsmasq (a restart that failed last
/// time) is restarted. `state_root` is the agent's state directory, where package
/// downloads land. Returns whether anything changed, so a second call is a no-op
/// (ARC-03).
pub fn apply_gateway(
    pct: &dyn Pct,
    host: &dyn Host,
    gateway: &GatewayConfig,
    state_root: &Path,
) -> Result<bool, GatewayError> {
    let vmid = gateway.ct_vmid;
    guard(pct, gateway)?;
    let wanted = render_dnsmasq(gateway)?;
    install::ensure_dnsmasq(pct, host, vmid, state_root)?;
    let cloudflared_changed = cloudflared::ensure(pct, host, vmid, state_root)?;
    let tunnel_changed = tunnel::apply(pct, vmid, gateway.tunnel.as_ref())?;
    let dnsmasq_changed = apply_dnsmasq(pct, vmid, &wanted)?;
    let tailscale_changed = tailscale::apply(pct, vmid, gateway.tailscale.as_ref())?;
    Ok(cloudflared_changed || tunnel_changed || dnsmasq_changed || tailscale_changed)
}

fn apply_dnsmasq(pct: &dyn Pct, vmid: u32, wanted: &str) -> Result<bool, GatewayError> {
    let matches = file_matches(pct, vmid, wanted)?;
    if matches && dnsmasq_active(pct, vmid)? {
        return Ok(false);
    }
    if !matches {
        exec_ok(
            pct,
            vmid,
            "create config dir",
            &["mkdir", "-p", "/etc/dnsmasq.d"],
            None,
        )?;
        // dnsmasq ignores dot-files in conf-dir, so a stale temp file cannot
        // duplicate dhcp-host lines. Any failure below removes it.
        let tmp = TMP_PATH;
        let conf = format!("--conf-file={tmp}");
        // Fixed script: the rendered text travels on stdin, never in the command line.
        let script = format!("cat > {tmp}");
        let result = exec_ok(
            pct,
            vmid,
            "write dnsmasq config",
            &["sh", "-c", &script],
            Some(wanted.as_bytes()),
        )
        .and_then(|_| {
            exec_ok(
                pct,
                vmid,
                "dnsmasq --test",
                &["dnsmasq", "--test", &conf],
                None,
            )
        })
        .and_then(|_| {
            exec_ok(
                pct,
                vmid,
                "install dnsmasq config",
                &["mv", tmp, CONFIG_PATH],
                None,
            )
        });
        if let Err(error) = result {
            let _ = exec(pct, vmid, &["rm", "-f", tmp], None);
            return Err(error);
        }
    }
    exec_ok(
        pct,
        vmid,
        "restart dnsmasq",
        &["systemctl", "restart", "dnsmasq"],
        None,
    )?;
    info!(vmid, "gateway dnsmasq config updated");
    Ok(true)
}

/// A data plane that sends the `Gateways` section into the containers and leaves
/// every other section to `inner`.
///
/// `current` asks the containers, not the stored file, so a gateway that was
/// rebuilt empty on this host shows up as a change and is configured again
/// from the stored config (NET-11). A gateway that cannot even be checked counts
/// as "not in place" so the apply step runs and reports its error, instead of
/// the error stopping the whole cycle.
pub struct GatewayPlane<D, P, H = RealHost> {
    inner: D,
    pct: P,
    /// Host commands (`apt-get`, `lxc-info`) for the dnsmasq install.
    host: H,
    /// The agent's state directory; package downloads land in `<root>/pkgs-<vmid>`.
    state_root: PathBuf,
}

/// The agent's state directory by default: the unit's `StateDirectory`.
const DEFAULT_STATE_ROOT: &str = "/var/lib/nephos-node";

impl<D, P> GatewayPlane<D, P, RealHost> {
    /// Wraps `inner`, using `pct` for the gateway containers and the real host.
    pub fn new(inner: D, pct: P) -> Self {
        Self {
            inner,
            pct,
            host: RealHost,
            state_root: PathBuf::from(DEFAULT_STATE_ROOT),
        }
    }
}

#[cfg(test)]
impl<D: DataPlane, P: Pct, H: Host> GatewayPlane<D, P, H> {
    /// Wraps `inner` with a chosen host runner and state directory root, so tests
    /// can fake the host commands.
    pub fn with_host(inner: D, pct: P, host: H, state_root: impl Into<PathBuf>) -> Self {
        Self {
            inner,
            pct,
            host,
            state_root: state_root.into(),
        }
    }
}

fn parse(text: &str) -> Result<Vec<GatewayConfig>, GatewayError> {
    Ok(serde_json::from_str(text)?)
}

impl<D: DataPlane, P: Pct, H: Host> DataPlane for GatewayPlane<D, P, H> {
    fn current(
        &self,
        section: ConfigSection,
        config: &DesiredHostConfig,
    ) -> Result<Option<String>, DataPlaneError> {
        let stored = self.inner.current(section, config)?;
        if section != ConfigSection::Gateways {
            return Ok(stored);
        }
        let Some(text) = stored else { return Ok(None) };
        for gateway in parse(&text)? {
            match in_place(&self.pct, &gateway) {
                Ok(true) => {}
                Ok(false) => return Ok(None),
                Err(error) => {
                    warn!(vmid = gateway.ct_vmid, %error, "gateway cannot be checked");
                    return Ok(None);
                }
            }
        }
        Ok(Some(text))
    }

    fn apply(
        &self,
        section: ConfigSection,
        rendered: &str,
        config: &DesiredHostConfig,
    ) -> Result<(), DataPlaneError> {
        if section == ConfigSection::Gateways {
            // Try every gateway; one broken container must not hide the others.
            let mut errors = Vec::new();
            for gateway in parse(rendered)? {
                if let Err(error) = apply_gateway(&self.pct, &self.host, &gateway, &self.state_root)
                {
                    errors.push(error.to_string());
                }
            }
            if !errors.is_empty() {
                return Err(GatewayError::Several(errors.join("; ")).into());
            }
        }
        self.inner.apply(section, rendered, config)
    }
}

#[cfg(test)]
mod tests;
