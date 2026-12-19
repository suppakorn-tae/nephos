//! Boots a disposable image clone and collects guest evidence.

use std::time::Instant;

use super::*;

impl TestBoot<'_> {
    /// Bring up the guest-agent channel on the verified clone and observe boot.
    pub(super) async fn observe(
        ops: &dyn VmOps,
        config: &TestBootConfig,
        req: &TestBootRequest,
    ) -> Result<(TestSignals, Option<Value>)> {
        // Configure: the guest-agent channel, so the clone can answer as
        // soon as the guest OS has the agent. Writing the same keys twice
        // gives the same config. `agent: 1` is the legacy enable value that
        // `create_vm` sends and PVE 9 accepts; PVE 9's schema rejects the
        // structured `enable` sub-key with a 400 (#986).
        ops.set_vm_config(
            req.vmid,
            &VmConfigUpdate::new()
                .set("agent", "1")
                .set("serial0", "socket"),
        )
        .await?;

        // Start: `None` means it is already running.
        if let Some(upid) = ops.start_vm(req.vmid).await? {
            ops.wait_task(&upid, config.task_timeout).await?;
        }

        let mut signals = TestSignals::default();

        // Boot: wait until the power status reads `running`. A read that
        // errors means "not running yet"; the deadline decides, not the
        // client.
        let boot_by = Instant::now() + config.boot_deadline;
        loop {
            if ops.is_running(req.vmid).await.unwrap_or(false) {
                break;
            }
            if Instant::now() >= boot_by {
                tracing::warn!(vmid = req.vmid, "test VM did not reach running");
                return Ok((signals, None));
            }
            tokio::time::sleep(config.status_poll).await;
        }
        // Console: does the console path answer at all (VM-09). Under slow
        // emulation the serial console is not up the instant the VM reports
        // running, so give it until the deadline before calling it missing;
        // a single probe there fails good images. A refused read (guard)
        // surfaces as an error, not as a missing console.
        let console_by = Instant::now() + config.console_deadline;
        loop {
            signals.console = ops.console_ok(req.vmid).await?;
            if signals.console || Instant::now() >= console_by {
                break;
            }
            tokio::time::sleep(config.status_poll).await;
        }
        if !signals.console {
            return Ok((signals, None));
        }

        // Keep watching the console while the agent is starting. A login
        // prompt also proves userspace is up when there is no agent.
        let agent = Self::wait_agent(ops, config, req.vmid);
        let console = ops.console_booted(req.vmid, config.agent_deadline);
        tokio::pin!(agent, console);
        tokio::select! {
            result = &mut agent => {
                signals.agent = result;
                signals.booted = result || console.await?;
            }
            result = &mut console => {
                signals.booted = result?;
                signals.agent = agent.await;
                signals.booted |= signals.agent;
            }
        }

        let mut packages = None;
        if signals.agent {
            // Cloud-init: `status: done` before the deadline, or not.
            signals.cloud_init = Self::wait_cloud_init(ops, config, req.vmid).await;
            if signals.cloud_init {
                // Read the package list the distro reports; it is recorded
                // with the build for the security check (IMG-04).
                packages = Self::read_packages(ops, config, req.vmid, &req.distro).await;
            }
        }
        Ok((signals, packages))
    }

    async fn wait_agent(ops: &dyn VmOps, config: &TestBootConfig, vmid: u32) -> bool {
        let by = Instant::now() + config.agent_deadline;
        loop {
            if ops.agent_ping(vmid).await.is_ok() {
                return true;
            }
            if Instant::now() >= by {
                return false;
            }
            tokio::time::sleep(config.status_poll).await;
        }
    }

    /// Ask the guest until `cloud-init status` reports `status: done` (exit
    /// code 0), or the deadline passes. The command is a side-effect-free
    /// report, so asking again is safe (ARC-03).
    async fn wait_cloud_init(ops: &dyn VmOps, config: &TestBootConfig, vmid: u32) -> bool {
        let by = Instant::now() + config.cloudinit_deadline;
        let command = vec!["cloud-init".to_owned(), "status".to_owned()];
        loop {
            if let Some(status) = Self::exec(ops, vmid, &command, by, config.exec_poll).await
                && status.exitcode == Some(0)
                && status
                    .out_data
                    .as_deref()
                    .is_some_and(|out| out.contains("status: done"))
            {
                return true;
            }
            if Instant::now() >= by {
                return false;
            }
            tokio::time::sleep(config.exec_poll).await;
        }
    }

    /// The distro's package list, as the guest reports it. `None` when
    /// nothing could be read: the label does not depend on it.
    async fn read_packages(
        ops: &dyn VmOps,
        config: &TestBootConfig,
        vmid: u32,
        distro: &str,
    ) -> Option<Value> {
        let command = package_command(distro)?;
        let by = Instant::now() + config.packages_deadline;
        let status = Self::exec(ops, vmid, &command, by, config.exec_poll).await?;
        if !status.exited || status.exitcode != Some(0) {
            return None;
        }
        let rows: Vec<Value> = status
            .out_data
            .as_deref()
            .unwrap_or_default()
            .lines()
            .filter_map(parse_package_line)
            .collect();
        if rows.is_empty() {
            None
        } else {
            Some(Value::Array(rows))
        }
    }

    /// Run one guest command once and follow its pid until it exits or the
    /// deadline passes. `agent_exec` is not retry-safe on its own
    /// (`pve-client`): the command is submitted once, then the checkpointed
    /// pid is polled — never re-submitted.
    async fn exec(
        ops: &dyn VmOps,
        vmid: u32,
        command: &[String],
        by: Instant,
        poll: Duration,
    ) -> Option<AgentExecStatus> {
        let pid = ops.agent_exec(vmid, command).await.ok()?;
        loop {
            let status = ops.agent_exec_status(vmid, pid).await.ok()?;
            if status.exited {
                return Some(status);
            }
            if Instant::now() >= by {
                return None;
            }
            tokio::time::sleep(poll).await;
        }
    }
}

/// The command that lists the installed packages, per distro family.
/// `None` for distros none of the families knows.
pub(super) fn package_command(distro: &str) -> Option<Vec<String>> {
    match distro {
        "ubuntu" | "debian" => Some(vec![
            "dpkg-query".to_owned(),
            "-W".to_owned(),
            "-f".to_owned(),
            "${binary:Package} ${binary:Version}\n".to_owned(),
        ]),
        "rocky" => Some(vec![
            "rpm".to_owned(),
            "-qa".to_owned(),
            "--queryformat".to_owned(),
            "%{NAME} %{VERSION}-%{RELEASE}\n".to_owned(),
        ]),
        _ => None,
    }
}

/// Parse one `name version` line of a package list into a JSON row.
pub(super) fn parse_package_line(line: &str) -> Option<Value> {
    let mut words = line.split_whitespace();
    let name = words.next()?;
    let version = words.next()?;
    Some(serde_json::json!({
        "name": name,
        "version": version,
    }))
}
