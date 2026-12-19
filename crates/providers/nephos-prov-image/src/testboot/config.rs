//! The timings and bounds one test boot runs under.

use std::time::Duration;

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
