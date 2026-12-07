//! The test boot (IMG-09, issue #40): after a build's template is made, boot
//! one fresh clone of it, see what answers, label the build **Full** or
//! **Basic**, and remove the test VM again.
//!
//! One build gets exactly one test boot: a build that already carries a label
//! is returned unchanged, so the job is safe to run again at any point
//! (ARC-03). The steps are built from calls that are each safe to repeat
//! (`pve-client` returns `None` where there is nothing left to do), the
//! test VMID is allocated by the database before it is used, and the
//! cleanup runs whether or not the guest answered.
//!
//! The labels follow IMG-09: **Full** when cloud-init completes *and* the
//! guest agent answers, **Basic** when the image boots and the console works
//! but one of them did not, **Failed** when it did not even boot. Only a
//! *Full* build is selectable for VM create (`builds::store`, issue #40).
//!
//! Every Proxmox call goes through the guarded `pve-client` (ARC-01); the
//! [`VmOps`] trait is what [`PveOps`] wraps, so the flow can be tested
//! without a Proxmox. The `pve-contract` workflow (label `needs-pve`) runs
//! the real thing against a nested Proxmox VE 9.

#[cfg(test)]
mod tests;

use std::time::{Duration, Instant};

use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

use crate::builds::store as builds_store;
use crate::builds::{TestResult, TestSignals};
use pve_client::{
    AgentExec, AgentExecStatus, CloneRequest, Error as PveError, PowerState, PveClient, Upid,
    VmConfigUpdate,
};

/// Why the test boot did not finish.
///
/// An infrastructure error (Proxmox unreachable, database refused a write)
/// is reported here, so the caller can retry the whole run; a guest that
/// did not answer is *not* an error — it is a label.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The VMID allocation or release failed.
    #[error("allocation: {0}")]
    Ipam(#[from] nephos_ipam::Error),
    /// A build row could not be read or written.
    #[error("build store: {0}")]
    Build(#[from] builds_store::Error),
    /// A Proxmox call failed or a guard refused it (ISO-01/02).
    #[error("proxmox: {0}")]
    Pve(#[from] pve_client::Error),
    /// The build has no template yet: the download must finish first.
    #[error("build {0} has no template yet; the download must finish first")]
    NoTemplate(Uuid),
    /// The stored template VMID is not a valid Proxmox VMID.
    #[error("build {0} carries template vmid {1}, which is not a Nephos VMID")]
    BadTemplate(Uuid, i32),
    /// The database handed out a VMID that does not fit the Proxmox range.
    #[error("allocated vmid {0} is not a Nephos VMID")]
    BadVmid(i32),
}

/// The result type of the test boot.
pub type Result<T> = std::result::Result<T, Error>;

/// The result type of one Proxmox call on [`VmOps`].
pub type OpsResult<T> = std::result::Result<T, PveError>;

/// The Proxmox side of one test boot, as the guarded client offers it
/// (ARC-01). One method per call the flow needs; [`PveOps`] is the real
/// implementation and the unit tests script a fake one.
///
/// All of them follow `pve-client`'s retry-safe contract: the mutating calls
/// (`clone_vm`, `start_vm`, `stop_vm`, `delete_vm`) return `None` instead of
/// a task when there is nothing left to do, so running a step twice gives
/// the same result (ARC-03).
#[async_trait::async_trait]
pub trait VmOps: Send + Sync {
    /// Clone the template to `req.new_vmid` (full clone, Nephos pool).
    async fn clone_vm(&self, req: &CloneRequest) -> OpsResult<Option<Upid>>;
    /// Wait for a Proxmox task to leave `running`.
    async fn wait_task(&self, upid: &Upid, timeout: Duration) -> OpsResult<()>;
    /// Apply config keys; setting the same values twice is a no-op.
    async fn set_vm_config(&self, vmid: u32, update: &VmConfigUpdate) -> OpsResult<()>;
    /// Power the VM on.
    async fn start_vm(&self, vmid: u32) -> OpsResult<Option<Upid>>;
    /// Force the VM off.
    async fn stop_vm(&self, vmid: u32) -> OpsResult<Option<Upid>>;
    /// Remove the VM.
    async fn delete_vm(&self, vmid: u32) -> OpsResult<Option<Upid>>;
    /// Whether the power status reads `running`.
    async fn is_running(&self, vmid: u32) -> OpsResult<bool>;
    /// Ping the qemu-guest-agent; `Ok(())` means the guest answered.
    async fn agent_ping(&self, vmid: u32) -> OpsResult<()>;
    /// Start a command (program plus arguments, no shell) in the guest and
    /// return its agent pid. Not retry-safe on its own: submit once, then
    /// poll the pid.
    async fn agent_exec(&self, vmid: u32, command: &[String]) -> OpsResult<u64>;
    /// The status of a command started by [`Self::agent_exec`].
    async fn agent_exec_status(&self, vmid: u32, pid: u64) -> OpsResult<AgentExecStatus>;
    /// Whether a console ticket is issued (serial port first, then the
    /// default display). A guard refusal is an error, never `false`:
    /// an isolation problem must not read as "no console" (ISO-01/02).
    async fn console_ok(&self, vmid: u32) -> OpsResult<bool>;
}

/// The real [`VmOps`]: every call goes through the guarded `pve-client`
/// (ARC-01), which enforces the VMID range, the Nephos pool and the Nephos
/// tag before Proxmox is ever asked (ISO-01/02).
#[derive(Debug, Clone)]
pub struct PveOps {
    client: PveClient,
}

impl PveOps {
    /// Wrap a client. Nothing is sent yet.
    pub fn new(client: PveClient) -> Self {
        Self { client }
    }
}

#[async_trait::async_trait]
impl VmOps for PveOps {
    async fn clone_vm(&self, req: &CloneRequest) -> OpsResult<Option<Upid>> {
        self.client.clone_vm(req).await
    }

    async fn wait_task(&self, upid: &Upid, timeout: Duration) -> OpsResult<()> {
        self.client.wait_task(upid, timeout).await
    }

    async fn set_vm_config(&self, vmid: u32, update: &VmConfigUpdate) -> OpsResult<()> {
        self.client.set_vm_config(vmid, update).await
    }

    async fn start_vm(&self, vmid: u32) -> OpsResult<Option<Upid>> {
        self.client.start_vm(vmid).await
    }

    async fn stop_vm(&self, vmid: u32) -> OpsResult<Option<Upid>> {
        self.client.stop_vm(vmid).await
    }

    async fn delete_vm(&self, vmid: u32) -> OpsResult<Option<Upid>> {
        self.client.delete_vm(vmid).await
    }

    async fn is_running(&self, vmid: u32) -> OpsResult<bool> {
        Ok(self.client.vm_status(vmid).await?.power() == PowerState::Running)
    }

    async fn agent_ping(&self, vmid: u32) -> OpsResult<()> {
        self.client.agent_ping(vmid).await
    }

    async fn agent_exec(&self, vmid: u32, command: &[String]) -> OpsResult<u64> {
        self.client
            .agent_exec(vmid, &AgentExec::new(command.to_vec()))
            .await
    }

    async fn agent_exec_status(&self, vmid: u32, pid: u64) -> OpsResult<AgentExecStatus> {
        self.client.agent_exec_status(vmid, pid).await
    }

    async fn console_ok(&self, vmid: u32) -> OpsResult<bool> {
        match self.client.term_ticket(vmid, Some(0)).await {
            Ok(_ticket) => Ok(true),
            // A refused read is never a missing console: say so.
            Err(e @ PveError::Guard(_)) => Err(e),
            // No serial device on this template — the default display counts.
            Err(_serial_error) => match self.client.term_ticket(vmid, None).await {
                Ok(_ticket) => Ok(true),
                Err(e @ PveError::Guard(_)) => Err(e),
                Err(_) => Ok(false),
            },
        }
    }
}

/// How long each wait of the test boot may take.
///
/// The whole run stays under the VMID reaper's grace period
/// (`nephos_ipam::VMID_REAPER_GRACE_MINUTES`), so even a run where every
/// wait uses all its time cannot have its VMID taken away underneath it
/// while the test VM still lives.
#[derive(Debug, Clone)]
pub struct TestBootConfig {
    /// The lowest VMID the allocation may hand out (ISO-01 floor).
    pub vmid_min: i32,
    /// How long one Proxmox task may run.
    pub task_timeout: Duration,
    /// How long to wait for the power status to read `running`.
    pub boot_deadline: Duration,
    /// How long to wait for the guest agent to answer a ping.
    pub agent_deadline: Duration,
    /// How long to wait for `cloud-init status` to report `done`.
    pub cloudinit_deadline: Duration,
    /// How long to wait for one guest command to exit.
    pub packages_deadline: Duration,
    /// The poll interval for power and agent checks.
    pub status_poll: Duration,
    /// The poll interval for a guest command's exit status.
    pub exec_poll: Duration,
}

impl Default for TestBootConfig {
    fn default() -> Self {
        Self {
            vmid_min: nephos_ipam::DEFAULT_VMID_MIN,
            task_timeout: Duration::from_secs(60),
            boot_deadline: Duration::from_secs(60),
            agent_deadline: Duration::from_secs(60),
            cloudinit_deadline: Duration::from_secs(90),
            packages_deadline: Duration::from_secs(30),
            status_poll: Duration::from_millis(500),
            exec_poll: Duration::from_millis(500),
        }
    }
}

/// What one test boot is asked to do, without the database row around it.
#[derive(Debug, Clone)]
pub struct TestBootRequest {
    /// The build's template to clone (must carry the Nephos tag and pool).
    pub template_vmid: u32,
    /// The VMID to run the test under (allocated by the database before the
    /// call; ARC-03).
    pub vmid: u32,
    /// The name the test VM gets while it lives.
    pub name: String,
    /// The release's distro, which picks how the package list is read.
    pub distro: String,
}

/// What one test boot found and left behind.
#[derive(Debug, Clone)]
pub struct Outcome {
    /// The build that was tested (`None` for a bare step run).
    pub build_id: Option<Uuid>,
    /// The VMID the test VM held while it lived.
    pub vmid: Option<u32>,
    /// The template it was cloned from.
    pub template_vmid: Option<u32>,
    /// What answered and what did not.
    pub signals: TestSignals,
    /// The label the signals add up to.
    pub label: TestResult,
    /// The package list read from the guest, when the agent answered
    /// (recorded for the security check, IMG-04).
    pub packages: Option<Value>,
}

/// The test-boot job (IMG-09).
///
/// ```text
/// read build      → builds::store::get_build_for_testing
/// clone template  → VmOps::clone_vm        (no-op when the clone is there)
/// configure       → VmOps::set_vm_config   (guest-agent channel on)
/// start VM        → VmOps::start_vm        (no-op when it already runs)
/// observe         → is_running, console_ok, agent_ping, cloud-init status
/// read packages   → agent exec dpkg-query / rpm -qa
/// cleanup         → stop_vm, delete_vm     (runs whatever was observed)
/// label Full/Basic → builds::store::record_test_result
/// ```
pub struct TestBoot<'a> {
    pool: &'a PgPool,
    ops: &'a dyn VmOps,
    config: TestBootConfig,
}

impl<'a> TestBoot<'a> {
    /// The test-boot job for one build: the pool reads and records, the
    /// guarded Proxmox operations come through `ops`, and the timings come
    /// from `config`.
    pub fn new(pool: &'a PgPool, ops: &'a dyn VmOps, config: TestBootConfig) -> Self {
        Self { pool, ops, config }
    }

    /// The job over the build `build_id`: test its template exactly once.
    ///
    /// A build that already carries a label is returned unchanged (one test
    /// boot per build, IMG-09). Otherwise the VMID is allocated from the
    /// database, [`Self::run_steps`] boots and cleans the test VM, and the
    /// label lands on `image_builds` before the VMID is released.
    pub async fn run(&self, build_id: Uuid) -> Result<Outcome> {
        let build = builds_store::get_build_for_testing(self.pool, build_id).await?;
        if build.test_result != TestResult::Pending {
            tracing::info!(
                build_id = %build_id,
                label = ?build.test_result,
                "build already labelled; one test boot per build (IMG-09)"
            );
            return Ok(Outcome {
                build_id: Some(build_id),
                vmid: None,
                template_vmid: None,
                signals: TestSignals::default(),
                label: build.test_result,
                packages: None,
            });
        }
        let template = build.template_vmid.ok_or(Error::NoTemplate(build_id))?;
        let template_vmid =
            u32::try_from(template).map_err(|_| Error::BadTemplate(build_id, template))?;

        // The VMID is written to the database before the first Proxmox call
        // (ARC-03); the reaper only takes back what nothing references after
        // its grace period, and the run below stays inside that period.
        let allocated = nephos_ipam::allocate_vmid(
            self.pool,
            nephos_ipam::VmidPurpose::Vm,
            self.config.vmid_min,
        )
        .await?;
        let vmid = u32::try_from(allocated).map_err(|_| Error::BadVmid(allocated))?;

        let req = TestBootRequest {
            template_vmid,
            vmid,
            name: test_vm_name(vmid),
            distro: build.distro.clone(),
        };
        let mut outcome = Self::run_steps(self.ops, &self.config, &req).await?;
        outcome.build_id = Some(build_id);

        builds_store::record_test_result(
            self.pool,
            build_id,
            outcome.label,
            outcome.packages.clone(),
        )
        .await?;
        nephos_ipam::release_vmid(self.pool, allocated).await?;

        tracing::info!(
            build_id = %build_id,
            vmid = vmid,
            label = ?outcome.label,
            booted = outcome.signals.booted,
            console = outcome.signals.console,
            agent = outcome.signals.agent,
            cloud_init = outcome.signals.cloud_init,
            "image test boot finished"
        );
        Ok(outcome)
    }

    /// The Proxmox-only steps of a test boot, driveable without a database
    /// (the `needs-pve` contract test uses them directly).
    ///
    /// Clone, configure, start, observe — and clean up: the test VM is
    /// stopped and removed whatever the observation found, so a finished run
    /// leaves no VM behind. A cleanup that fails returns an error, so the
    /// caller retries the whole boot instead of trusting a leftover.
    pub async fn run_steps(
        ops: &dyn VmOps,
        config: &TestBootConfig,
        req: &TestBootRequest,
    ) -> Result<Outcome> {
        let observed = Self::observe(ops, config, req).await;
        let cleaned = Self::cleanup(ops, config, req.vmid).await;
        // Report what the observation found only after the cleanup ran its
        // course; a failed cleanup is the error that matters to the caller.
        let (signals, packages) = observed?;
        cleaned?;
        Ok(Outcome {
            build_id: None,
            vmid: Some(req.vmid),
            template_vmid: Some(req.template_vmid),
            label: signals.label(),
            signals,
            packages,
        })
    }

    /// Clone the template, bring up the guest-agent channel, start the VM,
    /// and read what answers.
    async fn observe(
        ops: &dyn VmOps,
        config: &TestBootConfig,
        req: &TestBootRequest,
    ) -> Result<(TestSignals, Option<Value>)> {
        // Clone: a full clone into the Nephos pool; `None` means the clone
        // is already there from an earlier run — nothing to do (ARC-03).
        let clone_req = CloneRequest {
            source_vmid: req.template_vmid,
            new_vmid: req.vmid,
            name: Some(req.name.clone()),
            target_node: None,
            storage: None,
        };
        if let Some(upid) = ops.clone_vm(&clone_req).await? {
            ops.wait_task(&upid, config.task_timeout).await?;
        }

        // Configure: the guest-agent channel, so the clone can answer as
        // soon as the guest OS has the agent. Writing the same keys twice
        // gives the same config.
        ops.set_vm_config(
            req.vmid,
            &VmConfigUpdate::new().set("agent", "enable=1,enabled=1"),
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
                signals.booted = true;
                break;
            }
            if Instant::now() >= boot_by {
                break;
            }
            tokio::time::sleep(config.status_poll).await;
        }
        if !signals.booted {
            tracing::warn!(vmid = req.vmid, "test VM did not reach running");
            return Ok((signals, None));
        }

        // Console: does the console path answer at all (VM-09). A refused
        // read (guard) surfaces as an error, not as a missing console.
        signals.console = ops.console_ok(req.vmid).await?;
        if !signals.console {
            return Ok((signals, None));
        }

        // Guest agent: ping until the guest answers or the deadline passes.
        let agent_by = Instant::now() + config.agent_deadline;
        loop {
            if ops.agent_ping(req.vmid).await.is_ok() {
                signals.agent = true;
                break;
            }
            if Instant::now() >= agent_by {
                break;
            }
            tokio::time::sleep(config.status_poll).await;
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

    /// Force the VM off and remove it: always runs, whatever was observed
    /// (acceptance: the test boot cleans up after itself). Both calls are
    /// no-ops when the VM is already gone (ARC-03).
    async fn cleanup(ops: &dyn VmOps, config: &TestBootConfig, vmid: u32) -> Result<()> {
        if let Some(upid) = ops.stop_vm(vmid).await? {
            ops.wait_task(&upid, config.task_timeout).await?;
        }
        if let Some(upid) = ops.delete_vm(vmid).await? {
            ops.wait_task(&upid, config.task_timeout).await?;
        }
        Ok(())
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

/// The name a test VM carries while it lives: recognisable, unique per
/// VMID, and valid as a Proxmox name.
fn test_vm_name(vmid: u32) -> String {
    format!("nephos-test-boot-{vmid}")
}

/// The command that lists the installed packages, per distro family.
/// `None` for distros none of the families knows.
fn package_command(distro: &str) -> Option<Vec<String>> {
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
fn parse_package_line(line: &str) -> Option<Value> {
    let mut words = line.split_whitespace();
    let name = words.next()?;
    let version = words.next()?;
    Some(serde_json::json!({
        "name": name,
        "version": version,
    }))
}
