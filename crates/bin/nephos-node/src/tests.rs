//! Cycle tests with a fake panel and a counting data plane (no host is touched).

use std::collections::HashMap;
use std::sync::Mutex;

use async_trait::async_trait;
use nephos_proto::{AgentReport, ApplyOutcome, ConfigSection, DesiredHostConfig};

use crate::cycle::{Agent, CycleOutcome};
use crate::dataplane::{DataPlane, DataPlaneError, FileDataPlane, SECTIONS};
use crate::panel::{Panel, PanelError};
use crate::state::StateDir;

pub(crate) const HOST: &str = "01936f8a-0000-7000-8000-000000000007";

pub(crate) fn config_json(version: u64, probes: bool) -> Vec<u8> {
    let arp = if probes {
        r#"[{"ip_id":"01936f8a-0000-7000-8000-000000000009","address":"10.10.40.5","interface":"vmbr0","interval_seconds":30}]"#
    } else {
        "[]"
    };
    format!(
        r#"{{"protocol_version":{{"major":1,"minor":0}},"host_id":"{HOST}","version":{version},
        "nat_rules":[],"vrf_routes":[],"keepalived_instances":[],"gateways":[],"arp_probes":{arp}}}"#
    )
    .into_bytes()
}

pub(crate) struct FakePanel {
    pub(crate) config: Mutex<Option<Vec<u8>>>,
    pub(crate) reports: Mutex<Vec<AgentReport>>,
}

impl FakePanel {
    pub(crate) fn serving(config: Option<Vec<u8>>) -> Self {
        Self {
            config: Mutex::new(config),
            reports: Mutex::new(Vec::new()),
        }
    }
    fn set(&self, config: Option<Vec<u8>>) {
        *self.config.lock().unwrap() = config;
    }
}

#[async_trait]
impl Panel for FakePanel {
    async fn fetch_config(&self) -> Result<Vec<u8>, PanelError> {
        self.config
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| PanelError::Unreachable("connection refused".into()))
    }
    async fn fetch_release(
        &self,
        _version: &semver::Version,
        _sha256: &str,
    ) -> Result<Vec<u8>, PanelError> {
        Err(PanelError::Unreachable("release download failed".into()))
    }
    async fn send_report(&self, report: &AgentReport) -> Result<(), PanelError> {
        self.reports.lock().unwrap().push(report.clone());
        Ok(())
    }
}

/// An in-memory host that counts every write.
#[derive(Default)]
struct CountingPlane {
    sections: Mutex<HashMap<&'static str, String>>,
    writes: Mutex<usize>,
}

impl CountingPlane {
    fn writes(&self) -> usize {
        *self.writes.lock().unwrap()
    }
}

impl DataPlane for &CountingPlane {
    fn current(
        &self,
        section: ConfigSection,
        _config: &DesiredHostConfig,
    ) -> Result<Option<String>, DataPlaneError> {
        let name = crate::dataplane::section_name(section);
        Ok(self.sections.lock().unwrap().get(name).cloned())
    }
    fn apply(
        &self,
        section: ConfigSection,
        rendered: &str,
        _config: &DesiredHostConfig,
    ) -> Result<(), DataPlaneError> {
        *self.writes.lock().unwrap() += 1;
        self.sections
            .lock()
            .unwrap()
            .insert(crate::dataplane::section_name(section), rendered.to_owned());
        Ok(())
    }
}

#[tokio::test]
async fn applying_the_same_config_twice_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let plane = CountingPlane::default();
    let agent = Agent {
        panel: FakePanel::serving(Some(config_json(3, true))),
        dataplane: &plane,
        state: StateDir::new(dir.path()),
    };

    let first = agent.run_once(false).await.unwrap();
    assert!(
        matches!(first, CycleOutcome::Done { ref changed, outcome: ApplyOutcome::Applied } if changed.len() == SECTIONS.len())
    );
    let writes_after_first = plane.writes();

    let second = agent.run_once(false).await.unwrap();
    assert_eq!(
        second,
        CycleOutcome::Done {
            changed: vec![],
            outcome: ApplyOutcome::Applied
        }
    );
    assert_eq!(plane.writes(), writes_after_first, "second apply wrote");

    let reports = agent.panel.reports.lock().unwrap();
    assert_eq!(reports.len(), 2);
    assert!(reports.iter().all(|r| r.applied_version == 3));
}

#[tokio::test]
async fn applying_twice_on_the_real_file_plane_leaves_files_identical() {
    let dir = tempfile::tempdir().unwrap();
    let state = StateDir::new(dir.path());
    let agent = Agent {
        panel: FakePanel::serving(Some(config_json(1, true))),
        dataplane: FileDataPlane::new(state.rendered_dir()),
        state: state.clone(),
    };
    agent.run_once(false).await.unwrap();
    let read = || {
        let mut files: Vec<_> = std::fs::read_dir(state.rendered_dir())
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        files.sort();
        files
            .into_iter()
            .map(|p| {
                (
                    std::fs::read_to_string(&p).unwrap(),
                    std::fs::metadata(&p).unwrap().modified().unwrap(),
                )
            })
            .collect::<Vec<_>>()
    };
    let before = read();
    agent.run_once(false).await.unwrap();
    assert_eq!(before, read(), "content and mtimes unchanged");
}

#[tokio::test]
async fn panel_down_leaves_the_data_plane_and_last_config_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let plane = CountingPlane::default();
    let agent = Agent {
        panel: FakePanel::serving(Some(config_json(2, true))),
        dataplane: &plane,
        state: StateDir::new(dir.path()),
    };
    agent.run_once(false).await.unwrap();
    let writes = plane.writes();

    agent.panel.set(None);
    for _ in 0..3 {
        assert_eq!(
            agent.run_once(false).await.unwrap(),
            CycleOutcome::PanelUnreachable
        );
    }
    assert_eq!(
        plane.writes(),
        writes,
        "data plane was touched while the panel was down"
    );
    assert_eq!(agent.state.load_last_config().unwrap().unwrap().version, 2);
    assert_eq!(agent.panel.reports.lock().unwrap().len(), 1);

    // The panel comes back: the loop was still alive and picks up the next version.
    agent.panel.set(Some(config_json(3, false)));
    assert!(matches!(
        agent.run_once(false).await.unwrap(),
        CycleOutcome::Done { .. }
    ));
}

#[tokio::test]
async fn dry_run_plans_but_writes_and_reports_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let plane = CountingPlane::default();
    let agent = Agent {
        panel: FakePanel::serving(Some(config_json(1, true))),
        dataplane: &plane,
        state: StateDir::new(dir.path()),
    };
    let CycleOutcome::DryRun(plan) = agent.run_once(true).await.unwrap() else {
        panic!("expected a plan");
    };
    assert_eq!(plan.len(), SECTIONS.len());
    assert_eq!(plane.writes(), 0);
    assert!(agent.state.load_last_config().unwrap().is_none());
    assert!(agent.panel.reports.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_newer_minor_config_is_refused_and_the_previous_one_stays() {
    let dir = tempfile::tempdir().unwrap();
    let plane = CountingPlane::default();
    let agent = Agent {
        panel: FakePanel::serving(Some(config_json(1, false))),
        dataplane: &plane,
        state: StateDir::new(dir.path()),
    };
    agent.run_once(false).await.unwrap();
    let writes = plane.writes();

    let newer = String::from_utf8(config_json(2, true))
        .unwrap()
        .replace(r#""minor":0"#, r#""minor":9"#)
        .into_bytes();
    agent.panel.set(Some(newer));
    assert_eq!(agent.run_once(false).await.unwrap(), CycleOutcome::Rejected);
    assert_eq!(plane.writes(), writes);
    let reports = agent.panel.reports.lock().unwrap();
    let last = reports.last().unwrap();
    assert_eq!(last.outcome, ApplyOutcome::Rejected);
    assert_eq!(last.refused_version, Some(2));
    assert_eq!(last.applied_version, 1);
}

#[tokio::test]
async fn an_older_config_is_ignored() {
    let dir = tempfile::tempdir().unwrap();
    let plane = CountingPlane::default();
    let agent = Agent {
        panel: FakePanel::serving(Some(config_json(5, true))),
        dataplane: &plane,
        state: StateDir::new(dir.path()),
    };
    agent.run_once(false).await.unwrap();
    let writes = plane.writes();
    agent.panel.set(Some(config_json(4, false)));
    assert_eq!(agent.run_once(false).await.unwrap(), CycleOutcome::Stale);
    assert_eq!(plane.writes(), writes);
}

/// Builds a config body for `host_id` at `version` with no sections.
fn config_bytes(version: u64, host_id: &str) -> Vec<u8> {
    format!(
        r#"{{"protocol_version":{{"major":1,"minor":0}},"host_id":"{host_id}","version":{version},
        "nat_rules":[],"vrf_routes":[],"keepalived_instances":[],"gateways":[],"arp_probes":[]}}"#
    )
    .into_bytes()
}

#[tokio::test]
async fn config_for_another_host_is_rejected_and_not_applied() {
    let dir = tempfile::tempdir().unwrap();
    let plane = CountingPlane::default();
    let state = StateDir::new(dir.path());
    // Enrol the agent for host id(1); the panel serves a config for host id(2).
    std::fs::write(
        dir.path().join("enrolled.json"),
        r#"{"panel_url":"https://cloud.example.com","host_id":"01936f8a-0000-7000-8000-000000000001"}"#,
    )
    .unwrap();
    let agent = Agent {
        panel: FakePanel::serving(Some(config_bytes(
            1,
            "01936f8a-0000-7000-8000-000000000002",
        ))),
        dataplane: &plane,
        state: state.clone(),
    };
    assert_eq!(agent.run_once(false).await.unwrap(), CycleOutcome::Rejected);
    assert_eq!(plane.writes(), 0, "data plane was touched for another host");
    assert!(
        agent.panel.reports.lock().unwrap().is_empty(),
        "report sent for another host"
    );
}

#[tokio::test]
async fn config_for_this_host_is_applied() {
    let dir = tempfile::tempdir().unwrap();
    let plane = CountingPlane::default();
    let state = StateDir::new(dir.path());
    std::fs::write(
        dir.path().join("enrolled.json"),
        r#"{"panel_url":"https://cloud.example.com","host_id":"01936f8a-0000-7000-8000-000000000001"}"#,
    )
    .unwrap();
    let agent = Agent {
        panel: FakePanel::serving(Some(config_bytes(
            1,
            "01936f8a-0000-7000-8000-000000000001",
        ))),
        dataplane: &plane,
        state: state.clone(),
    };
    assert!(matches!(
        agent.run_once(false).await.unwrap(),
        CycleOutcome::Done {
            outcome: ApplyOutcome::Applied,
            ..
        }
    ));
    assert!(plane.writes() > 0, "data plane was not touched");
    assert!(
        !agent.panel.reports.lock().unwrap().is_empty(),
        "no report sent"
    );
}

#[tokio::test]
async fn enrolment_without_host_id_accepts_any_config() {
    let dir = tempfile::tempdir().unwrap();
    let plane = CountingPlane::default();
    let state = StateDir::new(dir.path());
    // Old enrolment file: no host_id key.
    std::fs::write(
        dir.path().join("enrolled.json"),
        r#"{"panel_url":"https://cloud.example.com"}"#,
    )
    .unwrap();
    let agent = Agent {
        panel: FakePanel::serving(Some(config_bytes(1, HOST))),
        dataplane: &plane,
        state: state.clone(),
    };
    let enrolled = agent.state.load_enrolled().unwrap().unwrap();
    assert!(
        enrolled.host_id.is_none(),
        "old enrolment loads without host_id"
    );
    assert!(
        matches!(
            agent.run_once(false).await.unwrap(),
            CycleOutcome::Done {
                outcome: ApplyOutcome::Applied,
                ..
            }
        ),
        "config accepted without enrolment host_id"
    );
}

#[tokio::test]
async fn corrupt_last_config_is_treated_as_none() {
    let dir = tempfile::tempdir().unwrap();
    let plane = CountingPlane::default();
    let state = StateDir::new(dir.path());
    std::fs::write(dir.path().join("last-config.json"), "{not json").unwrap();
    let agent = Agent {
        panel: FakePanel::serving(Some(config_bytes(1, HOST))),
        dataplane: &plane,
        state: state.clone(),
    };
    assert!(
        matches!(
            agent.run_once(false).await.unwrap(),
            CycleOutcome::Done {
                outcome: ApplyOutcome::Applied,
                ..
            }
        ),
        "cycle did not recover from a corrupt last config"
    );
    // The corrupt file now holds the new config.
    let last = agent.state.load_last_config().unwrap().unwrap();
    assert_eq!(last.version, 1);
}
