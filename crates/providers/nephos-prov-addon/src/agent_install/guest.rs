//! The guest a script runs in: a small trait so tests can script it, and the
//! adapter that runs commands through the QEMU guest agent in `pve-client`.

use std::future::Future;
use std::time::Duration;

use pve_client::{AgentExec, AgentRunError, AgentRunOptions, PveClient};

/// How a finished command ended.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GuestOutput {
    /// Exit code when it ended normally.
    pub exit_code: Option<i32>,
    /// Signal when it ended abnormally.
    pub signal: Option<i32>,
    /// Standard error.
    pub stderr: String,
}

impl GuestOutput {
    pub(super) fn success(&self) -> bool {
        self.exit_code == Some(0) && self.signal.is_none()
    }
}

/// Why a command did not finish. The command may still be running in the
/// guest, so the caller must not start another one in its place.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GuestError {
    /// The guest agent is not configured, not running, or stopped answering.
    #[error("guest agent unavailable: {message}")]
    Unavailable {
        message: String,
        /// The agent PID when the command had already started.
        pid: Option<u64>,
    },
    /// The command was still running when the time limit passed.
    #[error("timed out after {secs} s")]
    Timeout { secs: u64, pid: u64 },
    /// The command was still running after the poll budget.
    #[error("did not exit after {polls} polls")]
    NeverExits { polls: u32, pid: u64 },
    /// Any other client error, such as a guard refusal.
    #[error("{0}")]
    Other(String),
}

impl GuestError {
    /// The agent PID of a command that started but did not finish: wait on it
    /// again instead of starting the command a second time.
    pub fn pid(&self) -> Option<u64> {
        match self {
            Self::Unavailable { pid, .. } => *pid,
            Self::Timeout { pid, .. } | Self::NeverExits { pid, .. } => Some(*pid),
            Self::Other(_) => None,
        }
    }
}

/// Runs one command to completion inside one guest.
pub trait Guest: Send + Sync {
    /// Run `command` (program plus arguments, no shell quoting) and wait up to
    /// `timeout` for it to exit. With `resume` (the PID of an earlier command
    /// that did not finish) it only waits on that command and starts nothing.
    fn run(
        &self,
        command: Vec<String>,
        timeout: Duration,
        resume: Option<u64>,
    ) -> impl Future<Output = Result<GuestOutput, GuestError>> + Send;
}

/// A Nephos-owned VM reached through the guest agent. `pve-client` applies the
/// isolation guards (ISO-01/02) on every call.
pub struct PveGuest<'a> {
    client: &'a PveClient,
    vmid: u32,
}

impl<'a> PveGuest<'a> {
    pub fn new(client: &'a PveClient, vmid: u32) -> Self {
        Self { client, vmid }
    }
}

impl Guest for PveGuest<'_> {
    async fn run(
        &self,
        command: Vec<String>,
        timeout: Duration,
        resume: Option<u64>,
    ) -> Result<GuestOutput, GuestError> {
        let options = AgentRunOptions {
            timeout,
            ..AgentRunOptions::default()
        };
        let result = match resume {
            Some(pid) => self.client.agent_wait(self.vmid, pid, &options).await,
            None => {
                self.client
                    .agent_run(self.vmid, &AgentExec::new(command), &options)
                    .await
            }
        };
        match result {
            Ok(outcome) => Ok(GuestOutput {
                exit_code: outcome.exit_code,
                signal: outcome.signal,
                stderr: outcome.stderr,
            }),
            Err(AgentRunError::Unavailable { message, pid, .. }) => {
                Err(GuestError::Unavailable { message, pid })
            }
            Err(AgentRunError::Timeout { secs, pid, .. }) => Err(GuestError::Timeout { secs, pid }),
            Err(AgentRunError::NeverExits { polls, pid, .. }) => {
                Err(GuestError::NeverExits { polls, pid })
            }
            Err(AgentRunError::Pve(error)) => Err(GuestError::Other(error.to_string())),
        }
    }
}
