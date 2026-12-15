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
    #[error("guest agent unavailable: {0}")]
    Unavailable(String),
    /// The command was still running when the time limit passed.
    #[error("timed out after {0} s")]
    Timeout(u64),
    /// The command was still running after the poll budget.
    #[error("did not exit after {0} polls")]
    NeverExits(u32),
    /// Any other client error, such as a guard refusal.
    #[error("{0}")]
    Other(String),
}

/// Runs one command to completion inside one guest.
pub trait Guest: Send + Sync {
    /// Run `command` (program plus arguments, no shell quoting) and wait up to
    /// `timeout` for it to exit.
    fn run(
        &self,
        command: Vec<String>,
        timeout: Duration,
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
    ) -> Result<GuestOutput, GuestError> {
        let options = AgentRunOptions {
            timeout,
            ..AgentRunOptions::default()
        };
        match self
            .client
            .agent_run(self.vmid, &AgentExec::new(command), &options)
            .await
        {
            Ok(outcome) => Ok(GuestOutput {
                exit_code: outcome.exit_code,
                signal: outcome.signal,
                stderr: outcome.stderr,
            }),
            Err(AgentRunError::Unavailable { message, .. }) => {
                Err(GuestError::Unavailable(message))
            }
            Err(AgentRunError::Timeout { secs, .. }) => Err(GuestError::Timeout(secs)),
            Err(AgentRunError::NeverExits { polls, .. }) => Err(GuestError::NeverExits(polls)),
            Err(AgentRunError::Pve(error)) => Err(GuestError::Other(error.to_string())),
        }
    }
}
