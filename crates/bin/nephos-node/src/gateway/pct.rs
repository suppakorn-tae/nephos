//! The only place that runs `pct`. Everything else talks to the [`Pct`] trait.

use std::io::Write as _;
use std::process::{Command, Stdio};

use super::GatewayError;

/// Runs a command inside a gateway container (`pct exec`). A fake stands in for tests.
pub trait Pct: Send + Sync {
    /// Runs `argv` in container `vmid` with `stdin`; returns stdout on exit status 0.
    /// `Ok(None)` means the command ran and exited non-zero.
    fn exec(
        &self,
        vmid: u32,
        argv: &[&str],
        stdin: Option<&[u8]>,
    ) -> Result<Option<String>, GatewayError>;
}

/// `pct exec <vmid> -- <argv>`; arguments are passed as an argv, never through a shell.
pub struct RealPct;

impl Pct for RealPct {
    fn exec(
        &self,
        vmid: u32,
        argv: &[&str],
        stdin: Option<&[u8]>,
    ) -> Result<Option<String>, GatewayError> {
        let io = |source| GatewayError::Spawn { vmid, source };
        let mut child = Command::new("pct")
            .arg("exec")
            .arg(vmid.to_string())
            .arg("--")
            .args(argv)
            .stdin(if stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(io)?;
        if let (Some(data), Some(mut pipe)) = (stdin, child.stdin.take()) {
            pipe.write_all(data).map_err(io)?;
        }
        let output = child.wait_with_output().map_err(io)?;
        Ok(output
            .status
            .success()
            .then(|| String::from_utf8_lossy(&output.stdout).into_owned()))
    }
}
