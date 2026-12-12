//! Joins and updates the gateway subnet router without exposing its one-use key.

use std::{net::Ipv4Addr, str::FromStr};

use nephos_proto::{TailscaleAuthKey, TailscaleConfig};
use serde::Deserialize;

use super::{GatewayError, Pct, exec};

const JOIN: &str = r#"set -eu
install -d -m 700 /etc/nephos
test ! -L /etc/nephos
test "$(stat -c %u:%a /etc/nephos)" = 0:700
key=/etc/nephos/.tailscale-key
umask 077
rm -f -- "$key"
trap 'rm -f -- "$key"' EXIT
dd of="$key" conv=excl status=none
test "$(stat -c %u:%a "$key")" = 0:600
tailscale up --auth-key "file:$key" --hostname="$1" --advertise-routes="$2" --accept-dns=false --timeout=20s
rm -f -- "$key"
"#;
const NO_KEY: &str = "test ! -e /etc/nephos/.tailscale-key && test ! -L /etc/nephos/.tailscale-key";
const CLEAN_KEY: &str = r#"test ! -L /etc/nephos && rm -f -- /etc/nephos/.tailscale-key"#;

#[derive(Deserialize)]
struct Status {
    #[serde(rename = "BackendState")]
    backend: String,
    #[serde(rename = "TUN")]
    tun: bool,
    #[serde(rename = "HaveNodeKey", default)]
    have_node_key: bool,
    #[serde(rename = "Self")]
    own: Option<Identity>,
}

#[derive(Deserialize)]
struct Identity {
    #[serde(rename = "ID")]
    id: String,
    #[serde(rename = "HostName")]
    hostname: String,
    #[serde(rename = "Tags", default)]
    tags: Vec<String>,
}

#[derive(Deserialize)]
struct Prefs {
    #[serde(rename = "AdvertiseRoutes")]
    routes: Option<Vec<String>>,
}

enum State<'a> {
    Join(&'a TailscaleAuthKey),
    Update,
    Current,
}

pub(super) fn in_place(
    pct: &dyn Pct,
    vmid: u32,
    config: Option<&TailscaleConfig>,
) -> Result<bool, GatewayError> {
    let Some(config) = config else {
        return Ok(true);
    };
    Ok(matches!(state(pct, vmid, config)?, State::Current))
}

pub(super) fn apply(
    pct: &dyn Pct,
    vmid: u32,
    config: Option<&TailscaleConfig>,
) -> Result<bool, GatewayError> {
    let Some(config) = config else {
        return Ok(false);
    };
    let state = state(pct, vmid, config)?;
    if matches!(state, State::Current) {
        return Ok(false);
    }
    quiet_exec(
        pct,
        vmid,
        "enable Tailscale IPv4 forwarding",
        &["sysctl", "-w", "net.ipv4.ip_forward=1"],
        None,
    )?;
    let routes = config.routes.join(",");
    match state {
        State::Join(key) => {
            quiet_exec(
                pct,
                vmid,
                "join Tailscale",
                &[
                    "sh",
                    "-c",
                    JOIN,
                    "join-tailscale",
                    &config.hostname,
                    &routes,
                ],
                Some(key.expose().as_bytes()),
            )?;
        }
        State::Update => {
            quiet_exec(
                pct,
                vmid,
                "clean up the Tailscale key",
                &["sh", "-c", CLEAN_KEY],
                None,
            )?;
            quiet_exec(
                pct,
                vmid,
                "update Tailscale routes",
                &["tailscale", "set", &format!("--advertise-routes={routes}")],
                None,
            )?;
        }
        State::Current => {}
    }
    Ok(true)
}

fn state<'a>(
    pct: &dyn Pct,
    vmid: u32,
    config: &'a TailscaleConfig,
) -> Result<State<'a>, GatewayError> {
    if config.routes.iter().any(|route| {
        !route
            .strip_suffix("/24")
            .and_then(|ip| Ipv4Addr::from_str(ip).ok())
            .is_some_and(|ip| ip.octets()[3] == 0)
    }) {
        return Err(failed(vmid, "invalid gateway Tailscale subnet"));
    }
    let status = quiet_exec(
        pct,
        vmid,
        "read Tailscale status (tailscaled must be installed and running)",
        &["tailscale", "status", "--json", "--peers=false"],
        None,
    )?;
    let status: Status =
        serde_json::from_str(&status).map_err(|_| failed(vmid, "read Tailscale status"))?;
    if !status.tun {
        return Err(failed(vmid, "gateway Tailscale requires /dev/net/tun"));
    }
    let identity = status.own.filter(|own| !own.id.is_empty());
    if status.backend == "NeedsLogin"
        && !status.have_node_key
        && identity.is_none()
        && config.device_id.is_none()
    {
        return config
            .auth_key
            .as_ref()
            .filter(|key| !key.expose().is_empty())
            .map(State::Join)
            .ok_or_else(|| failed(vmid, "no gateway Tailscale enrollment key"));
    }
    let is_expected = identity.is_some_and(|own| {
        own.hostname == config.hostname
            && own.tags.contains(&config.tag)
            && config.device_id.as_ref().is_none_or(|id| id == &own.id)
    });
    if status.backend != "Running" || !is_expected {
        return Err(failed(
            vmid,
            "gateway Tailscale identity could not be verified",
        ));
    }

    let prefs = quiet_exec(
        pct,
        vmid,
        "read Tailscale routes",
        &["tailscale", "debug", "prefs"],
        None,
    )?;
    let prefs: Prefs =
        serde_json::from_str(&prefs).map_err(|_| failed(vmid, "read Tailscale routes"))?;
    let mut advertised = prefs.routes.unwrap_or_default();
    advertised.sort_unstable();
    let mut desired = config.routes.clone();
    desired.sort_unstable();
    let forwarding = quiet_exec(
        pct,
        vmid,
        "read Tailscale IPv4 forwarding",
        &["sysctl", "-n", "net.ipv4.ip_forward"],
        None,
    )?;
    if advertised == desired
        && forwarding.trim() == "1"
        && exec(pct, vmid, &["sh", "-c", NO_KEY], None)?.success
    {
        return Ok(State::Current);
    }
    Ok(State::Update)
}

fn failed(vmid: u32, step: &'static str) -> GatewayError {
    GatewayError::Failed {
        vmid,
        step,
        stderr: "gateway Tailscale reconciliation failed".into(),
    }
}

// Command output may include enrollment credentials. Do not propagate it into
// gateway errors, which are logged and included in the agent report.
fn quiet_exec(
    pct: &dyn Pct,
    vmid: u32,
    step: &'static str,
    argv: &[&str],
    stdin: Option<&[u8]>,
) -> Result<String, GatewayError> {
    let out = exec(pct, vmid, argv, stdin).map_err(|_| failed(vmid, step))?;
    if !out.success {
        return Err(failed(vmid, step));
    }
    Ok(out.stdout)
}

#[cfg(test)]
#[path = "tailscale_tests.rs"]
mod tests;
