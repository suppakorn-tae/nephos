//! Run a command in the guest through the QEMU guest agent and wait for it:
//! `agent/exec`, then `agent/exec-status` polls until the command exits.
//!
//! Every call goes through the VM guard (ISO-01/02) because it is built on
//! [`PveClient::agent_exec`] and [`PveClient::agent_exec_status`]. A non-zero
//! exit is a result, not an error. A guest agent that is not configured or not
//! running, a command that outlives the deadline, and a command that outlives
//! the poll budget are three distinct errors: none of them is a silent success.

use std::time::Duration;

use thiserror::Error;
use tokio::time::Instant;

use super::{AgentExec, AgentExecStatus};
use crate::client::PveClient;
use crate::error::Error;

/// How long [`PveClient::agent_run`] waits for a command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AgentRunOptions {
    /// Wall-clock limit from the start of the first poll.
    pub timeout: Duration,
    /// Pause between two `exec-status` polls.
    pub poll_interval: Duration,
    /// Most polls before giving up, whatever the clock says.
    pub max_polls: u32,
}

impl Default for AgentRunOptions {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(600),
            poll_interval: Duration::from_secs(1),
            max_polls: 100_000,
        }
    }
}

/// The finished command: how it ended and what it printed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentOutcome {
    /// The guest process ID the agent returned.
    pub pid: u64,
    /// Exit code when the command ended normally.
    pub exit_code: Option<i32>,
    /// Signal when it ended abnormally.
    pub signal: Option<i32>,
    /// Standard output (as Proxmox decoded it).
    pub stdout: String,
    /// Standard error (as Proxmox decoded it).
    pub stderr: String,
    /// True when Proxmox cut the output off.
    pub stdout_truncated: bool,
    /// True when Proxmox cut the error output off.
    pub stderr_truncated: bool,
}

impl AgentOutcome {
    /// True only for a normal exit with code 0.
    pub fn success(&self) -> bool {
        self.exit_code == Some(0) && self.signal.is_none()
    }

    fn from_status(pid: u64, status: AgentExecStatus) -> Self {
        Self {
            pid,
            exit_code: status.exitcode,
            signal: status.signal,
            stdout: status.out_data.unwrap_or_default(),
            stderr: status.err_data.unwrap_or_default(),
            stdout_truncated: status.out_truncated,
            stderr_truncated: status.err_truncated,
        }
    }
}

/// Why [`PveClient::agent_run`] or [`PveClient::agent_wait`] did not return an
/// outcome.
#[derive(Debug, Error)]
pub enum AgentRunError {
    /// The guest agent is not configured, not running, or stopped answering.
    /// `pid` is `Some` when the command had already started.
    #[error("guest agent of VM {vmid} is unavailable: {message}")]
    Unavailable {
        /// The VM.
        vmid: u32,
        /// The agent PID when the command started before the agent went away.
        pid: Option<u64>,
        /// What Proxmox said.
        message: String,
    },
    /// The command was still running when the deadline passed. It may still
    /// be running: wait on the same PID again instead of starting it again.
    #[error("guest command {pid} on VM {vmid} still running after {secs} s")]
    Timeout {
        /// The VM.
        vmid: u32,
        /// The agent PID.
        pid: u64,
        /// How long we waited.
        secs: u64,
    },
    /// The command was still running after the poll budget was used up.
    #[error("guest command {pid} on VM {vmid} did not exit within {polls} polls")]
    NeverExits {
        /// The VM.
        vmid: u32,
        /// The agent PID.
        pid: u64,
        /// How many polls were made.
        polls: u32,
    },
    /// Any other client error: a guard refusal, an invalid command, a
    /// Proxmox error, a transport failure.
    #[error(transparent)]
    Pve(#[from] Error),
}

/// Proxmox reports a missing or silent agent as a plain API error.
fn agent_unavailable(error: &Error) -> Option<String> {
    let Error::Api { message, .. } = error else {
        return None;
    };
    let lower = message.to_ascii_lowercase();
    ["guest agent", "not running", "got timeout"]
        .iter()
        .any(|needle| lower.contains(needle))
        .then(|| message.clone())
}

impl PveClient {
    /// Run `exec` in the guest and wait for it to exit.
    ///
    /// Not retry-safe (ARC-03): each call starts the command again. To resume
    /// after a [`AgentRunError::Timeout`] or a crash, keep the PID and call
    /// [`Self::agent_wait`] with it.
    pub async fn agent_run(
        &self,
        vmid: u32,
        exec: &AgentExec,
        options: &AgentRunOptions,
    ) -> Result<AgentOutcome, AgentRunError> {
        let pid =
            self.agent_exec(vmid, exec)
                .await
                .map_err(|error| match agent_unavailable(&error) {
                    Some(message) => AgentRunError::Unavailable {
                        vmid,
                        pid: None,
                        message,
                    },
                    None => AgentRunError::Pve(error),
                })?;
        self.agent_wait(vmid, pid, options).await
    }

    /// Poll a command started by [`Self::agent_exec`] until it exits. Always
    /// polls at least once. Safe to repeat: it only reads.
    pub async fn agent_wait(
        &self,
        vmid: u32,
        pid: u64,
        options: &AgentRunOptions,
    ) -> Result<AgentOutcome, AgentRunError> {
        let started = Instant::now();
        let mut polls = 0u32;
        loop {
            let status =
                self.agent_exec_status(vmid, pid).await.map_err(
                    |error| match agent_unavailable(&error) {
                        Some(message) => AgentRunError::Unavailable {
                            vmid,
                            pid: Some(pid),
                            message,
                        },
                        None => AgentRunError::Pve(error),
                    },
                )?;
            polls = polls.saturating_add(1);
            if status.exited {
                return Ok(AgentOutcome::from_status(pid, status));
            }
            let elapsed = started.elapsed();
            if elapsed >= options.timeout {
                return Err(AgentRunError::Timeout {
                    vmid,
                    pid,
                    secs: options.timeout.as_secs(),
                });
            }
            if polls >= options.max_polls {
                return Err(AgentRunError::NeverExits { vmid, pid, polls });
            }
            tokio::time::sleep(options.poll_interval.min(options.timeout - elapsed)).await;
        }
    }
}
