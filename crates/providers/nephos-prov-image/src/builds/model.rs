//! The build row and the pure labelling rules of the test boot (IMG-09).

use serde::{Deserialize, Serialize};
use sqlx::Type;
use time::OffsetDateTime;
use uuid::Uuid;

/// What a test boot found about a build. Mirrors the `test_result` enum.
///
/// *Full* means cloud-init **and** the guest agent work, so the build may back
/// a new VM. *Basic* means the image boots and the console works, but at
/// least one of the two did not answer (IMG-09). *Failed* did not even boot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, Type)]
#[sqlx(type_name = "test_result", rename_all = "lowercase")]
pub enum TestResult {
    /// Not tested yet (the database default).
    #[default]
    Pending,
    /// Boots, cloud-init completes, the guest agent answers.
    Full,
    /// Boots and the console works, but cloud-init or the agent did not.
    Basic,
    /// Did not boot, or not even the console worked.
    Failed,
}

impl TestResult {
    /// Whether a new VM may be created from a build with this label
    /// (issue #40: only *Full* images are selectable for VM create).
    #[must_use]
    #[allow(
        unknown_lints,
        clippy::missing_const_in_fn_name,
        reason = "reads like a property"
    )]
    pub const fn is_selectable_for_vm_create(self) -> bool {
        matches!(self, Self::Full)
    }
}

/// What one test boot observed about a clone of a build's template.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TestSignals {
    /// The VM reached the running power state before the boot deadline.
    pub booted: bool,
    /// A console ticket was issued while it ran (serial or display).
    pub console: bool,
    /// The qemu-guest-agent answered a ping before the agent deadline.
    pub agent: bool,
    /// `cloud-init status` reported `status: done` before the deadline.
    pub cloud_init: bool,
}

impl TestSignals {
    /// The label one test boot gives a build.
    ///
    /// * `Full` — boots, console, cloud-init and the agent all work.
    /// * `Basic` — boots and the console works, but cloud-init or the agent
    ///   did not answer (IMG-09: a Basic build is not used for VM create).
    /// * `Failed` — it did not boot, or not even the console worked.
    #[must_use]
    pub const fn label(self) -> TestResult {
        if !(self.booted && self.console) {
            return TestResult::Failed;
        }
        if self.agent && self.cloud_init {
            TestResult::Full
        } else {
            TestResult::Basic
        }
    }
}

/// A build row: what the catalog and a VM create need to know about it.
#[derive(Clone, Debug, PartialEq, Eq, sqlx::FromRow)]
pub struct ImageBuild {
    /// Permanent id (UUIDv7, AD-09).
    pub id: Uuid,
    /// The release (family) this build is a version of.
    pub release_id: Uuid,
    /// The upstream serial, e.g. `20261203`.
    pub serial: String,
    /// Why it was pulled (`new_release`, `security`, `manual`, ...).
    pub reason: String,
    /// The test label.
    pub test_result: TestResult,
    /// When it was pulled, in UTC.
    pub pulled_at: OffsetDateTime,
}

/// The row the test boot works from: the build plus its release's distro.
#[derive(Clone, Debug, PartialEq, Eq, sqlx::FromRow)]
pub struct BuildUnderTest {
    /// Permanent id (UUIDv7, AD-09).
    pub id: Uuid,
    /// The release (family) this build is a version of.
    pub release_id: Uuid,
    /// The upstream serial, e.g. `20261203`.
    pub serial: String,
    /// The distro of the release (`ubuntu`, `debian`, `rocky`, ...), which
    /// decides how the test boot reads the package list.
    pub distro: String,
    /// The template the test boot clones, once the download made it
    /// (`None` while the build has no template yet).
    pub template_vmid: Option<i32>,
    /// The current label; the test boot only runs while it is `Pending`.
    pub test_result: TestResult,
    /// When it was last tested, if ever.
    pub tested_at: Option<OffsetDateTime>,
}
