//! Tests console-only boots and exposes the leased-clone fixture.

use super::*;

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

/// A real test boot over a scripted guest with working cloud-init and agent.
pub(crate) fn passing_test_boot() -> impl VmOps {
    Fake::scripted(Plan::default())
}

pub(crate) fn interrupted_test_boot() -> Fake {
    Fake::scripted(Plan {
        pause_clone: true,
        ..Plan::default()
    })
}

impl Fake {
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
