//! The operator's test-boot deadlines reach every path that boots a build (#1010).

use std::time::Duration;

use super::ImportWorker;
use crate::testboot_deadlines::TestBootDeadlines;

fn worker(deadlines: Option<TestBootDeadlines>) -> ImportWorker {
    let config =
        pve_client::Config::new("http://127.0.0.1:1", "nephos@pve!test", "test-token").unwrap();
    let worker = ImportWorker::configured(pve_client::PveClient::new(config).unwrap()).unwrap();
    match deadlines {
        Some(deadlines) => worker.with_deadlines(deadlines),
        None => worker,
    }
}

#[test]
fn unconfigured_worker_keeps_the_default_waits() {
    let config = worker(None).test_boot_config(10_000);
    assert_eq!(config.vmid_min, 10_000);
    assert_eq!(config.boot_deadline, Duration::from_secs(60));
    assert_eq!(config.agent_deadline, Duration::from_secs(60));
    assert_eq!(config.cloudinit_deadline, Duration::from_secs(90));
}

// `run_pending` (project imports) and `save_pending` (saved Virtual Machines)
// both build their `TestBootConfig` through `test_boot_config`.
#[test]
fn configured_deadlines_reach_the_import_and_save_paths() {
    let deadlines = TestBootDeadlines {
        boot: Duration::from_secs(301),
        agent: Duration::from_secs(302),
        cloudinit: Duration::from_secs(303),
    };
    let config = worker(Some(deadlines)).test_boot_config(12_345);
    assert_eq!(config.vmid_min, 12_345);
    assert_eq!(config.boot_deadline, Duration::from_secs(301));
    assert_eq!(config.agent_deadline, Duration::from_secs(302));
    assert_eq!(config.cloudinit_deadline, Duration::from_secs(303));
    assert_eq!(config.packages_deadline, Duration::from_secs(30));
}
