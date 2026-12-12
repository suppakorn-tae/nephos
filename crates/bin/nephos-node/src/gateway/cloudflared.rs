//! Install the pinned cloudflared package into a guarded gateway without guest internet.

use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

use sha2::{Digest, Sha256};

use super::{GatewayError, Pct};
use crate::host::{self, Host};

const VERSION: &str = "2025.11.1";
const SHA256: &str = "e83846d66a74ce975589be4ff256abc697e33ed909d718ee452c2f794bbfd3be";
const URL: &str = "https://github.com/cloudflare/cloudflared/releases/download/2025.11.1/cloudflared-linux-amd64.deb";
const DEST: &str = "/tmp/nephos-cloudflared.deb";

pub(super) fn installed(pct: &dyn Pct, vmid: u32) -> Result<bool, GatewayError> {
    let output = super::exec(
        pct,
        vmid,
        &["dpkg-query", "-W", "-f=${Status} ${Version}", "cloudflared"],
        None,
    )?;
    Ok(output.success && output.stdout.trim() == format!("install ok installed {VERSION}"))
}

/// Caller must run the gateway isolation guard before invoking this function.
pub(super) fn ensure(
    pct: &dyn Pct,
    host: &dyn Host,
    vmid: u32,
    state_root: &Path,
) -> Result<bool, GatewayError> {
    ensure_with(pct, host, vmid, state_root, SHA256)
}

fn ensure_with(
    pct: &dyn Pct,
    host: &dyn Host,
    vmid: u32,
    state_root: &Path,
    digest: &str,
) -> Result<bool, GatewayError> {
    if installed(pct, vmid)? {
        return Ok(false);
    }
    let dir = tempfile::Builder::new()
        .prefix("cloudflared-")
        .tempdir_in(state_root)
        .map_err(|source| GatewayError::PackageDir {
            path: state_root.to_owned(),
            source,
        })?;
    let package = dir.path().join("cloudflared.deb");
    let path = package.to_string_lossy();
    host::run_ok(
        host,
        "curl",
        &[
            "--fail",
            "--silent",
            "--show-error",
            "--location",
            "--proto",
            "=https",
            "--proto-redir",
            "=https",
            "--output",
            &path,
            URL,
        ],
        None,
    )?;
    let actual = hash_file(&package).map_err(|source| GatewayError::PackageDir {
        path: package.clone(),
        source,
    })?;
    if actual != digest {
        return Err(GatewayError::Failed {
            vmid,
            step: "verify cloudflared sha256",
            stderr: "package checksum mismatch".to_owned(),
        });
    }
    pct.push(vmid, &package, DEST)?;
    let result = super::exec_ok(
        pct,
        vmid,
        "install cloudflared",
        &["dpkg", "-i", DEST],
        None,
    );
    let cleanup = super::exec_ok(
        pct,
        vmid,
        "remove cloudflared package",
        &["rm", "-f", DEST],
        None,
    );
    result?;
    cleanup?;
    Ok(true)
}

fn hash_file(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut hash = Sha256::new();
    let mut buf = [0; 65536];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
    }
    let digits = b"0123456789abcdef";
    Ok(hash
        .finalize()
        .iter()
        .flat_map(|byte| {
            [
                char::from(digits[usize::from(byte >> 4)]),
                char::from(digits[usize::from(byte & 15)]),
            ]
        })
        .collect())
}

#[cfg(test)]
#[path = "cloudflared_tests.rs"]
mod tests;
