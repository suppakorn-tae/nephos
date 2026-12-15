//! QEMU guest agent (MON-03, VM-07): ping, execute a command, and read the
//! guest's network interfaces, filesystems, OS and user data.
//!
//! Every call goes through the VM guard first (ISO-01/02). The guest agent only
//! exists in a running VM, so a Proxmox error means "no agent" (or "not
//! running"), not a Nephos error: callers handle it as a missing capability.

use reqwest::Method;
use serde::Deserialize;

mod run;

pub use run::{AgentOutcome, AgentRunError, AgentRunOptions};

use crate::client::{GuestKind, PveClient};
use crate::config::Secret;
use crate::error::{Error, Result};
use crate::types::flexible_bool;

/// A command to run in the guest with `agent_exec`.
#[derive(Clone, PartialEq, Eq)]
pub struct AgentExec {
    command: Vec<String>,
    input_data: Option<String>,
}

impl std::fmt::Debug for AgentExec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentExec")
            .field("command", &self.command)
            .field(
                "input_data",
                &self.input_data.as_ref().map(|_| "[redacted]"),
            )
            .finish()
    }
}

impl AgentExec {
    /// A command as program plus arguments (no shell quoting is involved).
    pub fn new<S: Into<String>>(command: impl IntoIterator<Item = S>) -> Self {
        Self {
            command: command.into_iter().map(Into::into).collect(),
            input_data: None,
        }
    }

    /// Data passed to the command on standard input.
    pub fn input(mut self, data: impl Into<String>) -> Self {
        self.input_data = Some(data.into());
        self
    }

    fn validate(&self) -> Result<()> {
        if self.command.is_empty() {
            return Err(Error::Config("guest command is empty".into()));
        }
        let too_long = self.command.iter().any(|a| a.contains('\0'));
        if too_long {
            return Err(Error::Config("guest command contains a NUL byte".into()));
        }
        if self
            .input_data
            .as_ref()
            .is_some_and(|d| d.len() > 64 * 1024)
        {
            return Err(Error::Config("guest command input is over 64 KiB".into()));
        }
        Ok(())
    }
}

/// State of a command started by [`PveClient::agent_exec`].
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct AgentExecStatus {
    /// Whether the command has finished.
    #[serde(default, deserialize_with = "flexible_bool")]
    pub exited: bool,
    /// Exit code when it ended normally.
    #[serde(default)]
    pub exitcode: Option<i32>,
    /// Signal or exception code when it ended abnormally.
    #[serde(default)]
    pub signal: Option<i32>,
    /// Standard output (decoded by Proxmox).
    #[serde(default, rename = "out-data")]
    pub out_data: Option<String>,
    /// Standard error (decoded by Proxmox).
    #[serde(default, rename = "err-data")]
    pub err_data: Option<String>,
    /// True when the output was cut off.
    #[serde(default, rename = "out-truncated", deserialize_with = "flexible_bool")]
    pub out_truncated: bool,
    /// True when the error output was cut off.
    #[serde(default, rename = "err-truncated", deserialize_with = "flexible_bool")]
    pub err_truncated: bool,
}

/// One network interface reported by the guest.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct AgentInterface {
    /// Interface name, e.g. `eth0`.
    #[serde(default)]
    pub name: String,
    /// MAC address.
    #[serde(default, rename = "hardware-address")]
    pub hardware_address: Option<String>,
    /// Addresses on the interface.
    #[serde(default, rename = "ip-addresses")]
    pub ip_addresses: Vec<AgentIpAddress>,
}

/// One address on a guest interface.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct AgentIpAddress {
    /// The address.
    #[serde(default, rename = "ip-address")]
    pub address: String,
    /// `ipv4` or `ipv6`.
    #[serde(default, rename = "ip-address-type")]
    pub kind: String,
    /// Prefix length.
    #[serde(default)]
    pub prefix: Option<u16>,
}

/// One mounted filesystem in the guest.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct AgentFilesystem {
    /// Device name.
    #[serde(default)]
    pub name: String,
    /// Where it is mounted.
    #[serde(default)]
    pub mountpoint: String,
    /// Filesystem type, e.g. `ext4`.
    #[serde(default, rename = "type")]
    pub fs_type: String,
    /// Total size, bytes.
    #[serde(default, rename = "total-bytes")]
    pub total_bytes: Option<u64>,
    /// Used size, bytes.
    #[serde(default, rename = "used-bytes")]
    pub used_bytes: Option<u64>,
}

/// The guest's operating system, as the agent reports it.
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
pub struct AgentOsInfo {
    /// Machine-readable ID, e.g. `ubuntu`.
    #[serde(default)]
    pub id: Option<String>,
    /// Name, e.g. `Ubuntu`.
    #[serde(default)]
    pub name: Option<String>,
    /// Full name, e.g. `Ubuntu 24.04.1 LTS`.
    #[serde(default, rename = "pretty-name")]
    pub pretty_name: Option<String>,
    /// Version, e.g. `24.04.1 LTS (Noble Numbat)`.
    #[serde(default)]
    pub version: Option<String>,
    /// Kernel release, e.g. `6.8.0-45-generic`.
    #[serde(default, rename = "kernel-release")]
    pub kernel_release: Option<String>,
    /// Architecture, e.g. `x86_64`.
    #[serde(default)]
    pub machine: Option<String>,
}

/// The `{"result": ...}` envelope every generic agent command returns.
#[derive(Debug, Deserialize)]
struct AgentResult<T> {
    result: T,
}

impl PveClient {
    /// Ping the guest agent. `Ok` means it answered; a Proxmox error means the
    /// VM has no agent configured or the agent is not running.
    pub async fn agent_ping(&self, vmid: u32) -> Result<()> {
        let vm = self.require_guest(GuestKind::Vm, vmid).await?;
        self.send(
            Method::POST,
            &[
                "nodes",
                &vm.node,
                "qemu",
                &vmid.to_string(),
                "agent",
                "ping",
            ],
            &[],
            &[],
        )
        .await?;
        Ok(())
    }

    /// Start a command in the guest and return its agent PID. Poll
    /// [`Self::agent_exec_status`] for the result.
    ///
    /// Not retry-safe on its own (ARC-03): calling it twice starts the command
    /// twice. The engine or provider must checkpoint the returned PID before
    /// the step completes and, on retry, poll [`Self::agent_exec_status`] with
    /// the stored PID instead of re-submitting the exec.
    pub async fn agent_exec(&self, vmid: u32, exec: &AgentExec) -> Result<u64> {
        exec.validate()?;
        let vm = self.require_guest(GuestKind::Vm, vmid).await?;
        let mut form: Vec<(&str, String)> = exec
            .command
            .iter()
            .map(|arg| ("command", arg.clone()))
            .collect();
        if let Some(data) = &exec.input_data {
            form.push(("input-data", data.clone()));
        }
        let data = self
            .send(
                Method::POST,
                &[
                    "nodes",
                    &vm.node,
                    "qemu",
                    &vmid.to_string(),
                    "agent",
                    "exec",
                ],
                &[],
                &form,
            )
            .await
            .map_err(|error| match (error, &exec.input_data) {
                (Error::Api { status, .. }, Some(_)) => Error::Api {
                    status,
                    message: "guest exec with stdin failed".into(),
                },
                (error, _) => error,
            })?;
        data.get("pid")
            .and_then(serde_json::Value::as_u64)
            .ok_or_else(|| Error::Decode("guest agent exec returned no pid".into()))
    }

    /// Status and output of a command started by [`Self::agent_exec`].
    pub async fn agent_exec_status(&self, vmid: u32, pid: u64) -> Result<AgentExecStatus> {
        let vm = self.require_guest(GuestKind::Vm, vmid).await?;
        self.get(
            &[
                "nodes",
                &vm.node,
                "qemu",
                &vmid.to_string(),
                "agent",
                "exec-status",
            ],
            &[("pid", pid.to_string())],
        )
        .await
    }

    /// The guest's network interfaces and addresses (MON-03).
    pub async fn agent_interfaces(&self, vmid: u32) -> Result<Vec<AgentInterface>> {
        let vm = self.require_guest(GuestKind::Vm, vmid).await?;
        let data: AgentResult<Vec<AgentInterface>> = self
            .get(
                &[
                    "nodes",
                    &vm.node,
                    "qemu",
                    &vmid.to_string(),
                    "agent",
                    "network-get-interfaces",
                ],
                &[],
            )
            .await?;
        Ok(data.result)
    }

    /// The guest's mounted filesystems and usage (MON-03).
    pub async fn agent_filesystems(&self, vmid: u32) -> Result<Vec<AgentFilesystem>> {
        let vm = self.require_guest(GuestKind::Vm, vmid).await?;
        let data: AgentResult<Vec<AgentFilesystem>> = self
            .get(
                &[
                    "nodes",
                    &vm.node,
                    "qemu",
                    &vmid.to_string(),
                    "agent",
                    "get-fsinfo",
                ],
                &[],
            )
            .await?;
        Ok(data.result)
    }

    /// The guest's operating system (MON-03).
    pub async fn agent_os_info(&self, vmid: u32) -> Result<AgentOsInfo> {
        let vm = self.require_guest(GuestKind::Vm, vmid).await?;
        let data: AgentResult<AgentOsInfo> = self
            .get(
                &[
                    "nodes",
                    &vm.node,
                    "qemu",
                    &vmid.to_string(),
                    "agent",
                    "get-osinfo",
                ],
                &[],
            )
            .await?;
        Ok(data.result)
    }

    /// Set a guest user's password through the agent (VM-07). The password is
    /// never logged: it travels in a [`Secret`] and only the form body.
    pub async fn agent_set_user_password(
        &self,
        vmid: u32,
        username: &str,
        password: &Secret,
    ) -> Result<()> {
        if username.is_empty() || username.len() > 256 || username.chars().any(|c| c.is_control()) {
            return Err(Error::Config("invalid guest user name".into()));
        }
        let pw_len = password.expose().len();
        if !(5..=1024).contains(&pw_len) {
            return Err(Error::Config(
                "guest password must be 5 to 1024 bytes".into(),
            ));
        }
        let vm = self.require_guest(GuestKind::Vm, vmid).await?;
        self.send(
            Method::POST,
            &[
                "nodes",
                &vm.node,
                "qemu",
                &vmid.to_string(),
                "agent",
                "set-user-password",
            ],
            &[],
            &[
                ("username", username.to_owned()),
                ("password", password.expose().to_owned()),
                ("crypted", "0".into()),
            ],
        )
        .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_are_validated() {
        assert!(AgentExec::new(["echo", "hi"]).validate().is_ok());
        assert!(AgentExec::new(Vec::<String>::new()).validate().is_err());
        assert!(AgentExec::new(["echo", "a\0b"]).validate().is_err());
        assert!(
            AgentExec::new(["cat"])
                .input("x".repeat(64 * 1024 + 1))
                .validate()
                .is_err()
        );
    }

    #[test]
    fn agent_answers_deserialise() {
        let status: AgentExecStatus = serde_json::from_value(serde_json::json!({
            "exited": 1, "exitcode": 0, "out-data": "ok\n", "out-truncated": 0
        }))
        .unwrap();
        assert!(status.exited && !status.out_truncated);
        assert_eq!(status.out_data.as_deref(), Some("ok\n"));

        let net: AgentResult<Vec<AgentInterface>> = serde_json::from_value(serde_json::json!({
            "result": [{
                "name": "eth0",
                "hardware-address": "aa:bb:cc:dd:ee:ff",
                "ip-addresses": [{"ip-address": "10.10.40.5", "ip-address-type": "ipv4", "prefix": 24}]
            }]
        }))
        .unwrap();
        assert_eq!(net.result[0].ip_addresses[0].prefix, Some(24));

        let fs: AgentResult<Vec<AgentFilesystem>> = serde_json::from_value(serde_json::json!({
            "result": [{"name": "/dev/sda1", "mountpoint": "/", "type": "ext4",
                        "total-bytes": 100, "used-bytes": 40}]
        }))
        .unwrap();
        assert_eq!(fs.result[0].used_bytes, Some(40));
    }
}
