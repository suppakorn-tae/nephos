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
//! guest agent answers, **Basic** when guest boot and console are confirmed,
//! and **Failed** without evidence of a usable guest.
//!
//! Every Proxmox call goes through the guarded `pve-client` (ARC-01); the
//! [`VmOps`] trait is what [`PveOps`] wraps, so the flow can be tested
//! without a Proxmox. The `pve-contract` workflow (label `needs-pve`) runs
//! the real thing against a nested Proxmox VE 9.

mod console;
mod observe;
mod pve;
pub use pve::PveOps;
pub(crate) use pve::create_token;
#[cfg(test)]
pub(crate) mod tests;
#[cfg(test)]
use observe::{package_command, parse_package_line};
use std::time::Duration;

use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

use crate::builds::store as builds_store;
use crate::builds::{TestResult, TestSignals};
use pve_client::{AgentExecStatus, CloneRequest, Error as PveError, Upid, VmConfigUpdate};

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
    /// The quorum guard refused the initial clone before submitting it.
    #[error("test clone submission paused: {0}")]
    ClonePaused(#[source] PveError),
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

/// Result of a test boot.
pub type Result<T> = std::result::Result<T, Error>;

/// The result type of one Proxmox call on [`VmOps`].
pub type OpsResult<T> = std::result::Result<T, PveError>;

/// Guarded Proxmox operations for a test boot (ARC-01).
#[async_trait::async_trait]
pub trait VmOps: Send + Sync {
    /// Clone the template to `req.new_vmid` (full clone, Nephos pool).
    async fn clone_vm(&self, req: &CloneRequest) -> OpsResult<Option<Upid>>;
    /// Check for a test clone once any tasks from an earlier attempt have settled.
    async fn recover_clone(&self, template: u32, vmid: u32, name: &str) -> OpsResult<bool>;
    /// Reclaim a stranded clone once its submission settled; false without a recovery backend.
    async fn reclaim_stranded_clone(
        &self,
        _req: &TestBootRequest,
        _timeout: Duration,
    ) -> OpsResult<bool> {
        Ok(false)
    }
    /// Start freeing a disk left at a reserved VMID; `None` once verified gone.
    async fn free_clone_disk(&self, _: &str, _: &str, _: u32) -> OpsResult<Option<Upid>> {
        Ok(None)
    }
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
    /// Observe boot evidence from the serial or graphical console.
    async fn console_booted(&self, _vmid: u32, _deadline: Duration) -> OpsResult<bool> {
        Ok(false)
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
    /// How long to wait for the console path to answer before calling the
    /// console missing. Under slow emulation the serial console is not up the
    /// instant the VM reports running, so the check is retried until then.
    pub console_deadline: Duration,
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
            console_deadline: Duration::from_secs(60),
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

    /// The job over build `build_id`: test its template exactly once. A labelled
    /// build is returned unchanged (IMG-09); otherwise [`Self::run_steps`] boots
    /// and cleans the test VM and the label lands before the VMID is released.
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
            name: test_vm_name(build_id, vmid),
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
        let clone_req = CloneRequest {
            source_vmid: req.template_vmid,
            new_vmid: req.vmid,
            name: Some(req.name.clone()),
            target_node: None,
            storage: None,
        };
        let clone = ops
            .clone_vm(&clone_req)
            .await
            .map_err(|error| match error {
                PveError::ReadOnly | PveError::QuorumUnavailable(_) => Error::ClonePaused(error),
                _ => error.into(),
            })?;
        if let Some(upid) = clone {
            ops.wait_task(&upid, config.task_timeout).await?;
        }
        if !ops
            .recover_clone(req.template_vmid, req.vmid, &req.name)
            .await?
        {
            return Err(PveError::Config("the test clone is missing".into()).into());
        }

        Self::run_clone(ops, config, req).await
    }

    /// Tests a clone whose identity and settled tasks have already been checked.
    pub(crate) async fn run_clone(
        ops: &dyn VmOps,
        config: &TestBootConfig,
        req: &TestBootRequest,
    ) -> Result<Outcome> {
        let observed = match Self::observe(ops, config, req).await {
            Err(error @ Error::Pve(PveError::ReadOnly | PveError::QuorumUnavailable(_))) => {
                // Leave the verified clone available for the next writable run.
                return Err(error);
            }
            // Proxmox can lose quorum between the client's precheck and the
            // request, then refuse it with an API error that says so. Keep
            // the verified clone; deleting it fails the build without a boot.
            Err(Error::Pve(PveError::Api { status, message }))
                if message.to_ascii_lowercase().contains("quorum")
                    || message.to_ascii_lowercase().contains("quorate") =>
            {
                return Err(Error::Pve(PveError::Api { status, message }));
            }
            outcome => outcome,
        };
        let cleaned = Self::cleanup(ops, config, req).await;
        // Report what the observation found only after the cleanup ran its
        // course; a failed cleanup is the error that matters to the caller.
        cleaned?;
        let (signals, packages) = observed?;
        Ok(Outcome {
            build_id: None,
            vmid: Some(req.vmid),
            template_vmid: Some(req.template_vmid),
            label: signals.label(),
            signals,
            packages,
        })
    }

    /// Force the VM off and remove it: always runs, whatever was observed
    /// (acceptance: the test boot cleans up after itself). Both calls are
    /// no-ops when the VM is already gone (ARC-03).
    pub(crate) async fn cleanup(
        ops: &dyn VmOps,
        config: &TestBootConfig,
        req: &TestBootRequest,
    ) -> Result<()> {
        let vmid = req.vmid;
        if !ops
            .recover_clone(req.template_vmid, vmid, &req.name)
            .await?
        {
            return Ok(());
        }
        if let Some(upid) = ops.stop_vm(vmid).await? {
            ops.wait_task(&upid, config.task_timeout).await?;
        }
        if !ops
            .recover_clone(req.template_vmid, vmid, &req.name)
            .await?
        {
            return Ok(());
        }
        if let Some(upid) = ops.delete_vm(vmid).await? {
            ops.wait_task(&upid, config.task_timeout).await?;
        }
        Ok(())
    }
}

/// A Proxmox name bound to both the build and its test VMID.
pub(crate) fn test_vm_name(build: Uuid, vmid: u32) -> String {
    format!("nephos-test-{build}-{vmid}")
}
