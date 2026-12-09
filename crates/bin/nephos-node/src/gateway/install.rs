//! Installing dnsmasq into a stock Debian 13 gateway from the host (NET-11, AD-06):
//! the gateway itself may have no internet, so the host downloads exactly the
//! missing packages, resolving against the container's own dpkg status, and pushes
//! them in. Host and template are both Debian 13, so the packages match.

use std::fs;
use std::path::Path;

use super::{GatewayError, Pct};
use crate::host::{self, Host};

/// The one package a stock gateway must have (cloudflared and tailscale are phase 2).
const PACKAGE: &str = "dnsmasq";

/// dpkg-query's status line for a fully installed package.
const INSTALLED: &str = "install ok installed";

/// Whether the container has `dnsmasq`, installing it from the host when it lacks
/// the package. `Ok(true)` means packages were downloaded and installed this call;
/// `Ok(false)` means dnsmasq was already installed and nothing was touched.
///
/// The isolation guard must have run before this, as for every gateway step: it
/// executes commands in the container (`pct exec`, `pct push`) and on the host
/// (`apt-get`, `lxc-info`, through [`Host`]). Downloads land in
/// `<state_root>/pkgs-<vmid>` and are removed afterwards; a failure leaves the
/// directory behind, and the next cycle downloads and installs again.
pub fn ensure_dnsmasq(
    pct: &dyn Pct,
    host: &dyn Host,
    vmid: u32,
    state_root: &Path,
) -> Result<bool, GatewayError> {
    // 1. Already installed? dpkg-query exits non-zero for a missing package, which
    // `exec` reports as `success: false`; only the status line counts as installed.
    let status = super::exec(
        pct,
        vmid,
        &["dpkg-query", "-W", "-f=${Status}", PACKAGE],
        None,
    )?;
    if status.success && status.stdout.contains(INSTALLED) {
        return Ok(false);
    }
    // 2. Download on the host. The container's dpkg status makes apt resolve
    // against what the container has, so only the missing packages are fetched.
    let pid = container_pid(host, vmid)?;
    let dir = state_root.join(format!("pkgs-{vmid}"));
    fs::create_dir_all(&dir).map_err(|source| dir_error(&dir, source))?;
    let status_file = format!("Dir::State::status=/proc/{pid}/root/var/lib/dpkg/status");
    let archives = format!("Dir::Cache::archives={}", dir.display());
    let args = [
        "install",
        "--download-only",
        "-y",
        "--no-install-recommends",
        "-o",
        status_file.as_str(),
        "-o",
        archives.as_str(),
        PACKAGE,
    ];
    host::run_ok(host, "apt-get", &args, None)?;
    // 3. Push every downloaded package in and install it, then clean up both sides.
    let mut names: Vec<String> = Vec::new();
    for entry in fs::read_dir(&dir).map_err(|source| dir_error(&dir, source))? {
        let entry = entry.map_err(|source| dir_error(&dir, source))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.ends_with(".deb") {
            names.push(name);
        }
    }
    names.sort(); // a stable order, so a retry pushes the same packages
    let mut inside: Vec<String> = Vec::new();
    for name in &names {
        let dest = format!("/tmp/{name}");
        pct.push(vmid, &dir.join(name), &dest)?;
        inside.push(dest);
    }
    if !inside.is_empty() {
        let mut argv = vec!["dpkg".to_owned(), "-i".to_owned()];
        argv.extend(inside.iter().cloned());
        let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
        super::exec_ok(pct, vmid, "dpkg -i", &argv, None)?;
        let mut argv = vec!["rm".to_owned(), "-f".to_owned()];
        argv.extend(inside.iter().cloned());
        let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
        super::exec_ok(pct, vmid, "rm downloaded packages", &argv, None)?;
    }
    fs::remove_dir_all(&dir).map_err(|source| dir_error(&dir, source))?;
    // 4. Enable and start it now, so the gateway serves DNS and DHCP right away.
    super::exec_ok(
        pct,
        vmid,
        "systemctl enable --now dnsmasq",
        &["systemctl", "enable", "--now", PACKAGE],
        None,
    )?;
    Ok(true)
}

/// The container's init PID, from `lxc-info -n <vmid> -p -H`: the host reaches the
/// container's dpkg status through `/proc/<pid>/root`.
fn container_pid(host: &dyn Host, vmid: u32) -> Result<String, GatewayError> {
    let vmid_text = vmid.to_string();
    let out = host::run_ok(host, "lxc-info", &["-n", &vmid_text, "-p", "-H"], None)?;
    let pid = out.stdout.trim();
    if pid.is_empty() || !pid.bytes().all(|b| b.is_ascii_digit()) {
        return Err(GatewayError::Failed {
            vmid,
            step: "lxc-info -p -H",
            stderr: format!("no PID from lxc-info for container {vmid}"),
        });
    }
    Ok(pid.to_owned())
}

fn dir_error(path: &Path, source: std::io::Error) -> GatewayError {
    GatewayError::PackageDir {
        path: path.to_path_buf(),
        source,
    }
}
