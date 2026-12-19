//! Tests for the test boot: the pure helpers, the observation flow against a
//! scripted fake of the Proxmox side, and the whole job against a real
//! database (IMG-09, issue #40).
//!
//! The fake mirrors the retry-safe contract of `pve-client`: the mutating
//! calls return `None` instead of a task when there is nothing left to do,
//! and a guard refusal arrives as a guard error, never as a missing console
//! (ISO-01/02). The database tests start their own fresh database and return
//! early when no test PostgreSQL is reachable (the harness prints why).

use std::sync::Mutex;
use std::time::Duration;

use super::{
    Error, TestBoot, TestBootConfig, TestBootRequest, VmOps, package_command, parse_package_line,
    test_vm_name,
};
use crate::builds::{TestResult, TestSignals, store as builds_store};
use crate::testutil::{Seed, fresh_db, seed_build, seed_release};
use pve_client::{
    AgentExecStatus, CloneRequest, Error as PveError, GuardViolation, Upid, VmConfigUpdate,
};

/// The lowest VMID the guarded client accepts (ISO-01).
const VMID_FLOOR: u32 = 10_000;

// ---- pure helpers ---------------------------------------------------------

#[test]
fn package_command_picks_the_distro_tool() {
    let ubuntu = package_command("ubuntu").expect("ubuntu has a package tool");
    assert_eq!(ubuntu.first().expect("program"), "dpkg-query");
    assert_eq!(package_command("debian"), Some(ubuntu.clone()));
    let rocky = package_command("rocky").expect("rocky has a package tool");
    assert_eq!(rocky.first().expect("program"), "rpm");
    assert_eq!(
        package_command("gentoo"),
        None,
        "an unknown distro asks for nothing"
    );
}

#[test]
fn parse_package_line_splits_name_and_version() {
    assert_eq!(
        parse_package_line("linux 6.8.0-45"),
        Some(serde_json::json!({ "name": "linux", "version": "6.8.0-45" }))
    );
    assert_eq!(parse_package_line("   "), None, "a blank line is no row");
    assert_eq!(parse_package_line("lonely"), None, "one word is no version");
}

// ---- the scripted fake Proxmox ---------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Console {
    /// A ticket is issued: the console works.
    Works,
    /// Every ticket request fails for a plain reason: no console.
    Dead,
    /// A guard refuses the read: a setup problem, not a missing console.
    Refused,
}

/// The scripted behaviour of one fake Proxmox.
#[derive(Debug, Clone)]
struct Plan {
    pause_clone: bool,
    clone_read_only: bool,
    serial_login: bool,
    graphical_boot: bool,
    occupied_by_another_vm: bool,
    /// The test VM is still there from an earlier run: the clone finds it
    /// and has nothing left to do.
    clone_finds_existing: bool,
    /// Whether starting the VM returns a task to wait for.
    start_task: bool,
    /// The power status reads `stopped` for this many polls, then `running`.
    running_after_polls: usize,
    /// The VM never reaches `running`.
    never_runs: bool,
    /// Reading the power status fails: the client says nothing useful.
    status_reads_fail: bool,
    console: Console,
    /// The console ticket is refused for this many probes before it works:
    /// scripts the slow-emulation race where the serial console is not up the
    /// instant the VM reports running.
    console_false_times: usize,
    /// The qemu-guest-agent answers pings.
    agent_up: bool,
    /// `cloud-init status` reports `status: done`.
    cloud_init_done: bool,
    /// What the package query prints: one `name version` per line.
    packages_out: Option<&'static str>,
    /// The package query is not installed (exit code 2).
    package_cmd_fails: bool,
    /// Removing the VM fails for a plain reason.
    delete_fails: bool,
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
struct Observed {
    /// Every call, in order.
    calls: Vec<String>,
    vm_exists: bool,
    vm_running: bool,
    clone_in_flight: bool,
    read_only: bool,
    /// The start request is refused by Proxmox itself: status and message.
    start_refusal: Option<(u16, String)>,
    deleted: bool,
    boot_polls: usize,
    console_polls: usize,
    last_command: Vec<String>,
}
/// A fake [`VmOps`] the tests script, recording every call.
pub(crate) struct Fake {
    plan: Plan,
    observed: Mutex<Observed>,
}

impl Fake {
    fn scripted(plan: Plan) -> Self {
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
            return Err(import::api_refusal(*status, message));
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

fn request() -> TestBootRequest {
    TestBootRequest {
        template_vmid: 10_000,
        vmid: 10_042,
        name: test_vm_name(uuid::Uuid::now_v7(), 10_042),
        distro: "ubuntu".to_owned(),
    }
}

async fn run_scripted(plan: Plan) -> (super::Outcome, Fake) {
    let fake = Fake::scripted(plan);
    let outcome = TestBoot::run_steps(&fake, &fast_config(), &request())
        .await
        .expect("the test boot runs through");
    (outcome, fake)
}

async fn expect_error(plan: Plan) -> (Error, Fake) {
    let fake = Fake::scripted(plan);
    let Err(error) = TestBoot::run_steps(&fake, &fast_config(), &request()).await else {
        panic!("the run was expected to end with an error");
    };
    (error, fake)
}

/// The accepted criterion: the test boot cleans up after itself.
fn assert_cleaned_up(fake: &Fake) {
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

// ---- the labels a run produces ---------------------------------------------

#[tokio::test]
async fn full_label_when_cloud_init_and_the_agent_answer() {
    let (outcome, fake) = run_scripted(Plan::default()).await;
    assert_eq!(outcome.label, TestResult::Full);
    assert_eq!(
        outcome.signals,
        TestSignals {
            booted: true,
            console: true,
            agent: true,
            cloud_init: true,
        }
    );
    assert_eq!(
        outcome
            .packages
            .expect("a Full test reads the package list"),
        serde_json::json!([
            { "name": "linux", "version": "6.8.0-45" },
            { "name": "cloud-init", "version": "24.4-0ubuntu1" },
        ])
    );
    assert_cleaned_up(&fake);
    let calls = fake.calls();
    assert!(
        calls.iter().any(|c| c == "clone 10042"),
        "the template was cloned"
    );
    assert!(
        calls.iter().any(|c| c.starts_with("config 10042")),
        "the agent channel was set"
    );
    assert!(
        calls.iter().any(|c| c == "start 10042"),
        "the VM was started"
    );
    assert!(
        calls.iter().any(|c| c == "exec cloud-init status"),
        "cloud-init was asked"
    );
    assert!(
        calls.iter().any(|c| c.starts_with("exec dpkg-query")),
        "the packages were read the Ubuntu way"
    );
    // The steps go in the documented order, and the cleanup is last.
    let position = |prefix: &str| {
        calls
            .iter()
            .position(|c| c.starts_with(prefix))
            .unwrap_or(calls.len())
    };
    assert!(position("clone ") < position("config "));
    assert!(position("config ") < position("start "));
    assert!(position("start ") < position("console "));
    assert!(position("console ") < position("exec cloud-init"));
    assert!(position("exec cloud-init") < position("stop "));
}

#[tokio::test]
async fn unbootable_guest_with_a_console_ticket_fails() {
    let plan = Plan {
        agent_up: false,
        ..Default::default()
    };
    let (outcome, fake) = run_scripted(plan).await;
    assert_eq!(outcome.label, TestResult::Failed);
    assert!(!outcome.signals.booted && outcome.signals.console);
    assert!(!outcome.signals.agent && !outcome.signals.cloud_init);
    assert!(
        outcome.packages.is_none(),
        "nothing to read without an agent"
    );
    assert_cleaned_up(&fake);
    assert!(
        !fake.calls().iter().any(|c| c.starts_with("exec ")),
        "no command runs while nobody is watching"
    );
}

#[tokio::test]
async fn basic_label_when_cloud_init_never_reports_done() {
    let plan = Plan {
        cloud_init_done: false,
        ..Default::default()
    };
    let (outcome, fake) = run_scripted(plan).await;
    assert_eq!(outcome.label, TestResult::Basic);
    assert!(outcome.signals.agent, "the agent did answer");
    assert!(!outcome.signals.cloud_init, "but cloud-init never finished");
    assert!(
        outcome.packages.is_none(),
        "the package list waits for a settled system"
    );
    assert_cleaned_up(&fake);
}

#[tokio::test]
async fn failed_label_when_the_vm_never_runs() {
    let plan = Plan {
        never_runs: true,
        ..Default::default()
    };
    let (outcome, fake) = run_scripted(plan).await;
    assert_eq!(outcome.label, TestResult::Failed);
    assert!(!outcome.signals.booted);
    let calls = fake.calls();
    assert!(
        !calls.iter().any(|c| c.starts_with("console ")),
        "the console is not probed of a VM that never ran"
    );
    assert!(!calls.iter().any(|c| c.starts_with("exec ")));
    assert_cleaned_up(&fake);
}

#[tokio::test]
async fn the_boot_deadline_decides_and_a_dead_console_fails_the_build() {
    // Too slow to boot within the deadline: the deadline wins.
    let plan = Plan {
        running_after_polls: usize::MAX,
        ..Default::default()
    };
    let (outcome, fake) = run_scripted(plan).await;
    assert_eq!(outcome.label, TestResult::Failed);
    assert!(!outcome.signals.booted);
    assert_cleaned_up(&fake);

    // It runs, but no ticket is ever issued: not even the console works.
    let plan = Plan {
        console: Console::Dead,
        ..Default::default()
    };
    let (outcome, fake) = run_scripted(plan).await;
    assert_eq!(outcome.label, TestResult::Failed);
    assert!(!outcome.signals.booted);
    assert!(!outcome.signals.console);
    assert!(
        !outcome.signals.agent,
        "the agent is not asked of a dead console"
    );
    assert_cleaned_up(&fake);
}

#[tokio::test]
async fn a_console_that_comes_up_late_still_earns_a_label() {
    // The lab race: the VM is running, but the serial console is not up for
    // the first probes. The deadline loop keeps probing, so the build earns
    // its label instead of failing on a single missed probe.
    let plan = Plan {
        console_false_times: 2,
        ..Default::default()
    };
    let (outcome, fake) = run_scripted(plan).await;
    assert_eq!(outcome.label, TestResult::Full);
    assert!(outcome.signals.console, "the console answered in time");
    assert!(
        fake.observed().console_polls >= 3,
        "the console was probed again after the first misses"
    );
    assert_cleaned_up(&fake);
}

#[tokio::test]
async fn status_reads_that_fail_read_as_not_running_yet() {
    // A client that cannot read the power status does not fail the boot:
    // the deadline decides, and the cleanup runs either way.
    let plan = Plan {
        status_reads_fail: true,
        ..Default::default()
    };
    let (outcome, fake) = run_scripted(plan).await;
    assert_eq!(outcome.label, TestResult::Failed);
    assert!(!outcome.signals.booted);
    assert_cleaned_up(&fake);
}

// ---- the guards stay sharp (ISO-01/02) --------------------------------------

#[tokio::test]
async fn a_guard_refusal_is_an_error_and_never_a_missing_console() {
    let plan = Plan {
        console: Console::Refused,
        ..Default::default()
    };
    let (error, fake) = expect_error(plan).await;
    assert!(
        matches!(
            error,
            Error::Pve(PveError::Guard(GuardViolation::NotInPool { .. }))
        ),
        "an isolation problem is an error, not a label: {error:?}"
    );
    // Even on the error path the test VM is cleaned up.
    assert_cleaned_up(&fake);
}

#[tokio::test]
async fn vmids_below_the_floor_are_refused_before_anything_is_sent() {
    let fake = Fake::scripted(Plan::default());
    let mut req = request();
    req.vmid = 9_999;
    let Err(error) = TestBoot::run_steps(&fake, &fast_config(), &req).await else {
        panic!("a VMID below the floor must be refused");
    };
    assert!(
        matches!(
            error,
            Error::Pve(PveError::Guard(GuardViolation::VmidOutOfRange { .. }))
        ),
        "{error:?}"
    );
    assert!(
        !fake.observed().deleted,
        "nothing was created, nothing to clean"
    );
}

// ---- retry safety (ARC-03) ---------------------------------------------------

#[tokio::test]
async fn a_second_run_adopts_the_clone_that_is_still_there() {
    // The previous run left the test VM behind (a crash between two steps):
    // the clone finds it and does nothing, the run still reaches a label,
    // and the VM is removed at the end.
    let (outcome, fake) = run_scripted(Plan {
        clone_finds_existing: true,
        ..Default::default()
    })
    .await;
    assert_eq!(outcome.label, TestResult::Full);
    assert_cleaned_up(&fake);
    assert_eq!(
        fake.calls()
            .iter()
            .filter(|c| c.starts_with("clone "))
            .count(),
        1,
        "the clone is asked once and is a no-op"
    );
}

#[tokio::test]
async fn a_failed_cleanup_is_reported_and_not_a_label() {
    let plan = Plan {
        delete_fails: true,
        ..Default::default()
    };
    let (error, fake) = expect_error(plan).await;
    assert!(matches!(error, Error::Pve(_)), "{error:?}");
    assert!(
        !fake.observed().deleted,
        "the leftover is for the caller to retry"
    );
}

// ---- the whole job, with the database in the loop ---------------------------

#[tokio::test]
async fn run_labels_the_build_and_gives_the_vmid_back() {
    let Some((_test, db)) = fresh_db().await else {
        eprintln!("skip: no test PostgreSQL reachable");
        return;
    };
    let pool = db.pool();
    let release_id = seed_release(pool, "ubuntu-24").await;
    let build_id = seed_build(
        pool,
        release_id,
        &Seed {
            template_vmid: Some(10_000),
            ..Default::default()
        },
    )
    .await;

    let fake = Fake::scripted(Plan::default());
    let boot = TestBoot::new(pool, &fake, fast_config());
    let outcome = boot.run(build_id).await.expect("the job runs through");
    assert_eq!(outcome.build_id, Some(build_id));
    assert_eq!(outcome.label, TestResult::Full);
    assert_cleaned_up(&fake);

    // The label, the test time and the package list are on the build.
    let build = builds_store::get_build_for_testing(pool, build_id)
        .await
        .expect("the build is readable");
    assert_eq!(build.test_result, TestResult::Full);
    assert!(
        build.tested_at.is_some(),
        "the test time is kept (UTC, AD-11)"
    );
    let stored =
        sqlx::query_scalar::<_, String>("select packages::text from image_builds where id = $1")
            .bind(build_id)
            .fetch_one(pool)
            .await
            .expect("the packages are stored");
    assert!(stored.contains("linux") && stored.contains("6.8.0-45"));

    // The test VMID was allocated from the database and given back; the
    // template's own allocation stays (its build still references it).
    let test_vmid = i32::try_from(outcome.vmid.expect("the test VM held a VMID"))
        .expect("the test VMID fits the allocation range");
    let held = sqlx::query_scalar::<_, i64>("select count(*) from vmids where vmid = $1")
        .bind(test_vmid)
        .fetch_one(pool)
        .await
        .expect("the count reads back");
    assert_eq!(held, 0, "the test VMID is released again");
    let template_held = sqlx::query_scalar::<_, i64>("select count(*) from vmids where vmid = $1")
        .bind(10_000)
        .fetch_one(pool)
        .await
        .expect("the count reads back");
    assert_eq!(template_held, 1, "the template keeps its VMID");

    // One test boot per build (IMG-09): running the job again changes
    // nothing and sends nothing to Proxmox.
    let calls_before = fake.calls().len();
    let again = boot.run(build_id).await.expect("already tested");
    assert_eq!(again.label, TestResult::Full);
    assert_eq!(again.vmid, None, "no VM, no VMID, no calls");
    assert_eq!(
        fake.calls().len(),
        calls_before,
        "the second run stays silent"
    );
}

#[tokio::test]
async fn run_without_a_template_says_the_download_must_finish_first() {
    let Some((_test, db)) = fresh_db().await else {
        eprintln!("skip: no test PostgreSQL reachable");
        return;
    };
    let pool = db.pool();
    let release_id = seed_release(pool, "ubuntu-24").await;
    let build_id = seed_build(pool, release_id, &Seed::default()).await; // no template yet

    let fake = Fake::scripted(Plan::default());
    let boot = TestBoot::new(pool, &fake, fast_config());
    let Err(error) = boot.run(build_id).await else {
        panic!("a build without a template cannot be booted");
    };
    assert!(matches!(error, Error::NoTemplate(_)), "{error:?}");
    assert!(fake.calls().is_empty(), "Proxmox was not asked at all");

    let build = builds_store::get_build_for_testing(pool, build_id)
        .await
        .expect("the build is readable");
    assert_eq!(build.test_result, TestResult::Pending, "still pending");
}

#[tokio::test]
async fn run_keeps_the_build_pending_when_the_cleanup_fails() {
    let Some((_test, db)) = fresh_db().await else {
        eprintln!("skip: no test PostgreSQL reachable");
        return;
    };
    let pool = db.pool();
    let release_id = seed_release(pool, "ubuntu-24").await;
    let build_id = seed_build(
        pool,
        release_id,
        &Seed {
            template_vmid: Some(10_001),
            ..Default::default()
        },
    )
    .await;

    let fake = Fake::scripted(Plan {
        delete_fails: true,
        ..Default::default()
    });
    let boot = TestBoot::new(pool, &fake, fast_config());
    let Err(error) = boot.run(build_id).await else {
        panic!("a leftover VM must not pass as a tested build");
    };
    assert!(matches!(error, Error::Pve(_)), "{error:?}");

    // No label without a clean sweep: the build stays pending, so a retry
    // repeats the whole boot instead of trusting a leftover.
    let build = builds_store::get_build_for_testing(pool, build_id)
        .await
        .expect("the build is readable");
    assert_eq!(build.test_result, TestResult::Pending);
}

mod import;
pub(crate) use import::{
    interrupted_test_boot, passing_test_boot, paused_after_clone, plain_api_refusal_test_boot,
    read_only_test_boot, server_error_test_boot, start_refused_test_boot,
};
