//! The only place that runs `pct`. Everything else talks to the [`Pct`] trait.

use std::io::{Read, Write as _};
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use super::GatewayError;

/// How long one `pct exec` may take before the child is killed.
pub const EXEC_TIMEOUT: Duration = Duration::from_secs(30);

/// What a command inside a container printed and how it ended.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Output {
    /// Exit status 0.
    pub success: bool,
    /// Standard output.
    pub stdout: String,
    /// Standard error, kept for error messages.
    pub stderr: String,
}

/// Runs a command on the host's `pct`. A fake stands in for tests.
pub trait Pct: Send + Sync {
    /// Runs `pct <args>` with `stdin`. A non-zero exit is `Ok` with `success: false`.
    fn run(&self, args: &[&str], stdin: Option<&[u8]>) -> Result<Output, GatewayError>;

    /// Copies a host file into the container: `pct push <vmid> <source> <dest>`.
    fn push(&self, vmid: u32, source: &Path, dest: &str) -> Result<(), GatewayError> {
        let vmid_text = vmid.to_string();
        let source_text = source.to_string_lossy().into_owned();
        let dest_text = dest.to_owned();
        let out = self.run(&["push", &vmid_text, &source_text, &dest_text], None)?;
        if out.success {
            Ok(())
        } else {
            Err(GatewayError::Failed {
                vmid,
                step: "pct push",
                stderr: out.stderr.trim().to_owned(),
            })
        }
    }
}

/// `pct <args>`; arguments are passed as an argv, never through a shell.
pub struct RealPct;

fn drain(mut pipe: impl Read + Send + 'static) -> thread::JoinHandle<String> {
    thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = pipe.read_to_end(&mut bytes);
        String::from_utf8_lossy(&bytes).into_owned()
    })
}

impl Pct for RealPct {
    fn run(&self, args: &[&str], stdin: Option<&[u8]>) -> Result<Output, GatewayError> {
        let spawn = |source| GatewayError::Spawn {
            what: args.join(" "),
            source,
        };
        let mut child = Command::new("pct")
            .args(args)
            .stdin(if stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(spawn)?;
        let out = child.stdout.take().map(drain);
        let err = child.stderr.take().map(drain);
        if let (Some(data), Some(mut pipe)) = (stdin, child.stdin.take()) {
            let data = data.to_vec();
            // A thread, so a child that never reads cannot block us past the timeout.
            thread::spawn(move || {
                let _ = pipe.write_all(&data);
            });
        }
        let deadline = Instant::now() + EXEC_TIMEOUT;
        let status = loop {
            if let Some(status) = child.try_wait().map_err(spawn)? {
                break status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait(); // reap: no zombie
                return Err(GatewayError::Timeout {
                    what: args.join(" "),
                });
            }
            thread::sleep(Duration::from_millis(25));
        };
        let join = |h: Option<thread::JoinHandle<String>>| {
            h.and_then(|h| h.join().ok()).unwrap_or_default()
        };
        Ok(Output {
            success: status.success(),
            stdout: join(out),
            stderr: join(err),
        })
    }
}
