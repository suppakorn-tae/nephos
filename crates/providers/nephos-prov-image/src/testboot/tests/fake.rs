//! The scripted fake Proxmox side that the test-boot flow tests run against.

use std::sync::Mutex;
use std::time::Duration;

use super::import::api_refusal;
use crate::testboot::{
    Error, Outcome, TestBoot, TestBootConfig, TestBootRequest, VmOps, test_vm_name,
};
use pve_client::{
    AgentExecStatus, CloneRequest, Error as PveError, GuardViolation, Upid, VmConfigUpdate,
};

/// The lowest VMID the guarded client accepts (ISO-01).
const VMID_FLOOR: u32 = 10_000;

// ---- the scripted fake Proxmox ---------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Console {
    /// A ticket is issued: the console works.
    Works,
    /// Every ticket request fails for a plain reason: no console.
    Dead,
    /// A guard refuses the read: a setup problem, not a missing console.
    Refused,
}

/// The scripted behaviour of one fake Proxmox.
///
/// The fields are `pub(crate)`: the test modules script a run by writing a
/// `Plan { .. }` literal, and this fake is the single place they share.
#[derive(Debug, Clone)]
pub(crate) struct Plan {
    pub(crate) pause_clone: bool,
    pub(crate) clone_read_only: bool,
    pub(crate) serial_login: bool,
    pub(crate) graphical_boot: bool,
    pub(crate) occupied_by_another_vm: bool,
    /// The test VM is still there from an earlier run: the clone finds it
    /// and has nothing left to do.
    pub(crate) clone_finds_existing: bool,
    /// Whether starting the VM returns a task to wait for.
    pub(crate) start_task: bool,
    /// The power status reads `stopped` for this many polls, then `running`.
    pub(crate) running_after_polls: usize,
    /// The VM never reaches `running`.
    pub(crate) never_runs: bool,
    /// Reading the power status fails: the client says nothing useful.
    pub(crate) status_reads_fail: bool,
    pub(crate) console: Console,
    /// The console ticket is refused for this many probes before it works:
    /// scripts the slow-emulation race where the serial console is not up the
    /// instant the VM reports running.
    pub(crate) console_false_times: usize,
    /// The qemu-guest-agent answers pings.
    pub(crate) agent_up: bool,
    /// `cloud-init status` reports `status: done`.
    pub(crate) cloud_init_done: bool,
    /// What the package query prints: one `name version` per line.
    pub(crate) packages_out: Option<&'static str>,
    /// The package query is not installed (exit code 2).
    pub(crate) package_cmd_fails: bool,
    /// Removing the VM fails for a plain reason.
    pub(crate) delete_fails: bool,
}

impl Default for Plan {
    fn default() -> Self {
        Self {
            pause_clone: false,
            clone_read_only: false,
            serial_login: false,
            graphical_boot: false,
            occupied_by_another_vm: false,
            clone_finds_existing: false,
            start_task: true,
            running_after_polls: 0,
            never_runs: false,
            status_reads_fail: false,
            console: Console::Works,
            console_false_times: 0,
            agent_up: true,
            cloud_init_done: true,
            packages_out: Some("linux 6.8.0-45\ncloud-init 24.4-0ubuntu1\n"),
            package_cmd_fails: false,
            delete_fails: false,
        }
    }
}

#[derive(Debug, Default, Clone)]
pub(crate) struct Observed {
    /// Every call, in order.
    pub(crate) calls: Vec<String>,
    pub(crate) vm_exists: bool,
    pub(crate) vm_running: bool,
    pub(crate) clone_in_flight: bool,
    pub(crate) read_only: bool,
    /// The start request is refused by Proxmox itself: status and message.
    pub(crate) start_refusal: Option<(u16, String)>,
    pub(crate) deleted: bool,
    pub(crate) boot_polls: usize,
    pub(crate) console_polls: usize,
    pub(crate) last_command: Vec<String>,
}
/// A fake [`VmOps`] the tests script, recording every call.
pub(crate) struct Fake {
    plan: Plan,
    pub(crate) observed: Mutex<Observed>,
}

impl Fake {
    pub(crate) fn scripted(plan: Plan) -> Self {
        Self {
            plan,
            observed: Mutex::new(Observed::default()),
        }
    }
}

fn upid(task: &str) -> Upid {
    Upid::parse(&format!(
        "UPID:node-1:0003A2F1:00F4B5C2:6750A1B3:{task}:10001:nephos@pve!panel:"
    ))
    .expect("valid task id in tests")
}

fn status(exited: bool, exitcode: Option<i32>, out: Option<&str>) -> AgentExecStatus {
    AgentExecStatus {
        exited,
        exitcode,
        signal: None,
        out_data: out.map(str::to_owned),
        err_data: None,
        out_truncated: false,
        err_truncated: false,
    }
}

#[async_trait::async_trait]
impl VmOps for Fake {
    async fn clone_vm(&self, req: &CloneRequest) -> Result<Option<Upid>, PveError> {
        self.record(format!("clone {}", req.new_vmid));
        self.plan.check_clone_quorum()?;
        if req.new_vmid < VMID_FLOOR {
            return Err(PveError::Guard(GuardViolation::VmidOutOfRange {
                vmid: req.new_vmid,
                min: VMID_FLOOR,
            }));
        }
        let mut o = self.observed.lock().expect("no poisoning");
        if o.vm_exists {
            // The clone is already there: nothing left to do (ARC-03).
            return Ok(None);
        }
        let found_existing = self.plan.clone_finds_existing || self.plan.occupied_by_another_vm;
        o.vm_exists = true;
        o.clone_in_flight = self.plan.pause_clone;
        drop(o);
        if found_existing {
            return Ok(None);
        }
        Ok(Some(upid("qmclone")))
    }

    async fn recover_clone(
        &self,
        _template: u32,
        vmid: u32,
        _name: &str,
    ) -> Result<bool, PveError> {
        self.record(format!("recover {vmid}"));
        let observed = self.observed();
        if observed.clone_in_flight {
            return Err(PveError::Locked {
                vmid,
                lock: "clone".into(),
            });
        }
        if self.plan.occupied_by_another_vm {
            return Err(GuardViolation::NotOwned {
                kind: "image test clone",
                id: vmid.to_string(),
                why: "VMID is occupied by another guest".into(),
            }
            .into());
        }
        Ok(observed.vm_exists)
    }

    async fn wait_task(&self, upid: &Upid, _timeout: Duration) -> Result<(), PveError> {
        self.record(format!("wait {}", upid.as_str()));
        if self.plan.pause_clone && upid.as_str().contains(":qmclone:") {
            std::future::pending::<()>().await;
        }
        Ok(())
    }

    async fn set_vm_config(&self, vmid: u32, update: &VmConfigUpdate) -> Result<(), PveError> {
        self.record(format!("config {vmid} {update:?}"));
        if self.observed().read_only {
            return Err(PveError::ReadOnly);
        }
        Ok(())
    }

    async fn start_vm(&self, vmid: u32) -> Result<Option<Upid>, PveError> {
        self.record(format!("start {vmid}"));
        let mut o = self.observed.lock().expect("no poisoning");
        if !o.vm_exists {
            return Err(PveError::Config(format!("fake: no such vm {vmid}")));
        }
        if let Some((status, message)) = &o.start_refusal {
            return Err(api_refusal(*status, message));
        }
        if !self.plan.never_runs {
            o.vm_running = true;
        }
        let running = o.vm_running;
        drop(o);
        if self.plan.start_task && running {
            return Ok(Some(upid("qmstart")));
        }
        Ok(None)
    }

    async fn stop_vm(&self, vmid: u32) -> Result<Option<Upid>, PveError> {
        self.record(format!("stop {vmid}"));
        let mut o = self.observed.lock().expect("no poisoning");
        if !o.vm_running {
            return Ok(None); // already off: nothing left to do
        }
        o.vm_running = false;
        drop(o);
        Ok(Some(upid("qmstop")))
    }

    async fn delete_vm(&self, vmid: u32) -> Result<Option<Upid>, PveError> {
        self.record(format!("delete {vmid}"));
        if self.plan.delete_fails {
            return Err(PveError::Config("fake: delete failed".to_owned()));
        }
        let mut o = self.observed.lock().expect("no poisoning");
        if !o.vm_exists {
            return Ok(None); // already gone: nothing left to do
        }
        if o.read_only {
            return Err(PveError::ReadOnly);
        }
        o.vm_exists = false;
        o.deleted = true;
        drop(o);
        Ok(Some(upid("qmdestroy")))
    }

    async fn is_running(&self, _vmid: u32) -> Result<bool, PveError> {
        let mut o = self.observed.lock().expect("no poisoning");
        o.boot_polls += 1;
        let polls = o.boot_polls;
        let running = o.vm_running;
        drop(o);
        if self.plan.status_reads_fail {
            return Err(PveError::Config("fake: status read failed".to_owned()));
        }
        Ok(running && polls > self.plan.running_after_polls)
    }

    async fn agent_ping(&self, _vmid: u32) -> Result<(), PveError> {
        let running = self.observed.lock().expect("no poisoning").vm_running;
        if self.plan.agent_up && running {
            return Ok(());
        }
        Err(PveError::Config(
            "fake: the agent is not answering".to_owned(),
        ))
    }

    async fn agent_exec(&self, _vmid: u32, command: &[String]) -> Result<u64, PveError> {
        self.record(format!("exec {}", command.join(" ")));
        let mut o = self.observed.lock().expect("no poisoning");
        if !o.vm_running || !self.plan.agent_up {
            return Err(PveError::Config(
                "fake: no agent to run a command".to_owned(),
            ));
        }
        o.last_command = command.to_vec();
        Ok(42)
    }

    async fn agent_exec_status(&self, _vmid: u32, pid: u64) -> Result<AgentExecStatus, PveError> {
        if pid != 42 {
            return Err(PveError::Config("fake: unknown pid".to_owned()));
        }
        let command = self
            .observed
            .lock()
            .expect("no poisoning")
            .last_command
            .clone();
        let Some(first) = command.first() else {
            return Ok(status(true, Some(127), None));
        };
        if first == "cloud-init" {
            return Ok(if self.plan.cloud_init_done {
                status(
                    true,
                    Some(0),
                    Some("status: done (running: not running ...)"),
                )
            } else {
                status(true, Some(2), Some("status: running (running: still ...)"))
            });
        }
        if first == "dpkg-query" || first == "rpm" {
            if self.plan.package_cmd_fails {
                return Ok(status(true, Some(2), None));
            }
            return Ok(status(true, Some(0), self.plan.packages_out));
        }
        Ok(status(true, Some(127), None))
    }

    async fn console_booted(&self, _vmid: u32, _deadline: Duration) -> Result<bool, PveError> {
        Ok(self.plan.serial_login || self.plan.graphical_boot)
    }

    async fn console_ok(&self, vmid: u32) -> Result<bool, PveError> {
        self.record(format!("console {vmid}"));
        let polls = {
            let mut o = self.observed.lock().expect("no poisoning");
            o.console_polls += 1;
            o.console_polls
        };
        // Script the slow-emulation race: the ticket is refused for the first
        // `console_false_times` probes, then follows the plan.
        if polls <= self.plan.console_false_times {
            return Ok(false);
        }
        match self.plan.console {
            Console::Works => Ok(true),
            Console::Dead => Ok(false),
            Console::Refused => Err(PveError::Guard(GuardViolation::NotInPool {
                vmid,
                pool: "nephos".to_owned(),
            })),
        }
    }
}

pub(crate) fn fast_config() -> TestBootConfig {
    TestBootConfig {
        vmid_min: i32::try_from(VMID_FLOOR).expect("the floor fits the allocation range"),
        task_timeout: Duration::from_millis(20),
        boot_deadline: Duration::from_millis(250),
        console_deadline: Duration::from_millis(150),
        agent_deadline: Duration::from_millis(150),
        cloudinit_deadline: Duration::from_millis(150),
        packages_deadline: Duration::from_millis(100),
        status_poll: Duration::from_millis(1),
        exec_poll: Duration::from_millis(1),
    }
}

pub(crate) fn request() -> TestBootRequest {
    TestBootRequest {
        template_vmid: 10_000,
        vmid: 10_042,
        name: test_vm_name(uuid::Uuid::now_v7(), 10_042),
        distro: "ubuntu".to_owned(),
    }
}

pub(crate) async fn run_scripted(plan: Plan) -> (Outcome, Fake) {
    let fake = Fake::scripted(plan);
    let outcome = TestBoot::run_steps(&fake, &fast_config(), &request())
        .await
        .expect("the test boot runs through");
    (outcome, fake)
}

pub(crate) async fn expect_error(plan: Plan) -> (Error, Fake) {
    let fake = Fake::scripted(plan);
    let Err(error) = TestBoot::run_steps(&fake, &fast_config(), &request()).await else {
        panic!("the run was expected to end with an error");
    };
    (error, fake)
}

/// The accepted criterion: the test boot cleans up after itself.
pub(crate) fn assert_cleaned_up(fake: &Fake) {
    let observed = fake.observed();
    assert!(observed.deleted, "the test VM is removed again");
    assert!(!observed.vm_exists, "nothing is left behind");
    assert!(!observed.vm_running, "the test VM is off before removal");
    let calls = fake.calls();
    let stop = calls
        .iter()
        .position(|c| c.starts_with("stop "))
        .expect("the test VM was stopped");
    let delete = calls
        .iter()
        .position(|c| c.starts_with("delete "))
        .expect("the test VM was deleted");
    assert!(stop < delete, "first stop, then delete");
}
