//! Tests console-only boots and exposes the leased-clone fixture.

use super::*;

#[test]
fn test_vm_name_carries_the_vmid_and_stays_a_valid_name() {
    let build = uuid::Uuid::now_v7();
    let name = test_vm_name(build, 10_042);
    assert!(name.contains(&build.to_string()) && name.ends_with("-10042"));
    assert!(
        name.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-')),
        "a name Proxmox would take"
    );
}

#[tokio::test]
async fn serial_login_without_an_agent_earns_basic() {
    let (outcome, fake) = run_scripted(Plan {
        agent_up: false,
        serial_login: true,
        ..Default::default()
    })
    .await;
    assert_eq!(outcome.label, TestResult::Basic);
    assert!(outcome.signals.booted && outcome.signals.console);
    assert!(!outcome.signals.agent && !outcome.signals.cloud_init);
    assert_cleaned_up(&fake);
}

#[tokio::test]
async fn graphical_boot_without_serial_or_agent_earns_basic() {
    let (outcome, fake) = run_scripted(Plan {
        agent_up: false,
        graphical_boot: true,
        ..Default::default()
    })
    .await;
    assert_eq!(outcome.label, TestResult::Basic);
    assert!(outcome.signals.booted && outcome.signals.console);
    assert!(!outcome.signals.agent);
    assert_cleaned_up(&fake);
}

#[tokio::test]
async fn occupied_test_vmid_is_never_configured_or_cleaned_up() {
    let (error, fake) = expect_error(Plan {
        occupied_by_another_vm: true,
        ..Default::default()
    })
    .await;
    assert!(matches!(
        error,
        Error::Pve(PveError::Guard(GuardViolation::NotOwned { .. }))
    ));
    assert_eq!(fake.calls(), ["clone 10042", "recover 10042"]);
    assert!(fake.observed().vm_exists);
}

/// A real test boot over a scripted guest with working cloud-init and agent.
impl Plan {
    pub(super) fn check_clone_quorum(&self) -> Result<(), PveError> {
        if self.clone_read_only {
            Err(PveError::ReadOnly)
        } else {
            Ok(())
        }
    }
}

/// An API refusal, as Proxmox answers when it refuses a request itself.
pub(super) fn api_refusal(status: u16, message: &str) -> PveError {
    PveError::Api {
        status,
        message: message.to_owned(),
    }
}

pub(crate) fn read_only_test_boot() -> impl VmOps {
    Fake::scripted(Plan {
        clone_read_only: true,
        ..Plan::default()
    })
}

pub(crate) fn passing_test_boot() -> impl VmOps {
    Fake::scripted(Plan::default())
}

pub(crate) fn interrupted_test_boot() -> Fake {
    Fake::scripted(Plan {
        pause_clone: true,
        ..Plan::default()
    })
}

pub(crate) fn paused_after_clone() -> Fake {
    let fake = Fake::scripted(Plan::default());
    fake.observed.lock().expect("no poisoning").read_only = true;
    fake
}

/// The clone lands, then Proxmox itself refuses the start request: quorum
/// was lost after the client's precheck had passed. The refusal is the real
/// PVE cluster wording, answered with HTTP 500.
pub(crate) fn start_refused_test_boot() -> Fake {
    refusal_test_boot(500, "cluster not ready - no quorum?")
}

/// Proxmox refuses the start request for a plain API error, not quorum.
pub(crate) fn plain_api_refusal_test_boot() -> Fake {
    refusal_test_boot(400, "fake: parameter verification failed")
}

/// Proxmox answers the start with a 500 that is not a quorum refusal.
pub(crate) fn server_error_test_boot() -> Fake {
    refusal_test_boot(500, "fake: internal error")
}

fn refusal_test_boot(status: u16, message: &str) -> Fake {
    let fake = Fake::scripted(Plan::default());
    fake.observed.lock().expect("no poisoning").start_refusal = Some((status, message.to_owned()));
    fake
}

impl Fake {
    pub(super) fn record(&self, call: impl Into<String>) {
        self.observed
            .lock()
            .expect("no poisoning")
            .calls
            .push(call.into());
    }

    pub(crate) fn calls(&self) -> Vec<String> {
        self.observed.lock().expect("no poisoning").calls.clone()
    }

    pub(super) fn observed(&self) -> Observed {
        self.observed.lock().expect("no poisoning").clone()
    }

    pub(crate) fn restore_quorum(&self) {
        let mut o = self.observed.lock().expect("no poisoning");
        o.read_only = false;
        o.start_refusal = None;
    }

    pub(crate) fn clone_started(&self) -> bool {
        self.observed().vm_exists
    }

    pub(crate) fn finish_clone(&self) {
        self.observed.lock().expect("no poisoning").clone_in_flight = false;
    }

    pub(crate) fn clone_deleted(&self) -> bool {
        self.observed().deleted
    }
}
