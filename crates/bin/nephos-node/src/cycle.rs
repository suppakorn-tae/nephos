//! One pull, apply and report cycle, and the loop that repeats it.

use std::time::Duration;

use nephos_proto::{
    AgentReport, ApplyMessage, ApplyOutcome, ArpProbeResult, ConfigSection, DesiredHostConfig,
    PROTOCOL_VERSION, Severity,
};
use tracing::{info, warn};

use crate::arp_probe::{ProbeOutcome, probe_address};
use crate::dataplane::{DataPlane, apply_plan, render, section_name, sections};
use crate::host::{Host, RealHost};
use crate::keepalived::{STATE_DIR, state::read_states};
use crate::panel::Panel;
use crate::state::{StateDir, StateError};

/// A section whose rendered text differs from what the host has.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlannedChange {
    /// Which section changes.
    pub section: ConfigSection,
}

/// What one cycle did.
#[derive(Debug, PartialEq, Eq)]
pub enum CycleOutcome {
    /// The panel could not be reached; the data plane and the last config are untouched.
    PanelUnreachable,
    /// `--dry-run`: these changes would be made; nothing was written or reported.
    DryRun(Vec<PlannedChange>),
    /// The config is older than what is already applied; ignored.
    Stale,
    /// The config was applied (or already in place) and reported.
    Done {
        /// Sections that were changed on the host; empty when nothing differed.
        changed: Vec<ConfigSection>,
        /// Whether every section is in place.
        outcome: ApplyOutcome,
    },
    /// The config was refused and the previous one stays.
    Rejected,
}

/// The agent: a panel, a data plane, a host and a state directory.
pub struct Agent<P, D, H = RealHost> {
    /// How to reach the panel.
    pub panel: P,
    /// What touches the machine.
    pub dataplane: D,
    /// The host the ARP probes run on (IP-06).
    pub host: H,
    /// Where the last config lives.
    pub state: StateDir,
}

impl<P: Panel, D: DataPlane, H: Host> Agent<P, D, H> {
    /// Pulls the desired config, applies what differs, and reports.
    ///
    /// A panel outage is not an error: the cycle returns
    /// [`CycleOutcome::PanelUnreachable`] having touched nothing (NFR-01).
    pub async fn run_once(&self, dry_run: bool) -> anyhow::Result<CycleOutcome> {
        let body = match self.panel.fetch_config().await {
            Ok(body) => body,
            Err(error) => {
                warn!(%error, "panel unavailable; keeping the last applied config");
                return Ok(CycleOutcome::PanelUnreachable);
            }
        };
        let last = match self.state.load_last_config() {
            Ok(last) => last,
            Err(StateError::Corrupt { path, source }) => {
                warn!(
                    path = %path.display(),
                    error = %source,
                    "last applied config is corrupt; treating as none"
                );
                None
            }
            Err(error) => return Err(error.into()),
        };
        let applied_version = last.as_ref().map_or(0, |config| config.version);

        let config: DesiredHostConfig = match nephos_proto::decode(&body, PROTOCOL_VERSION) {
            Ok(config) => config,
            Err(rejected) => {
                warn!(detail = %rejected.detail, "refusing a config this build cannot decode");
                if !dry_run {
                    self.report_rejection(last.as_ref(), None, rejected.detail)
                        .await;
                }
                return Ok(CycleOutcome::Rejected);
            }
        };
        // Refuse a config meant for another host: the panel would refuse it anyway
        // (its own host_id check), and we must not send a report for a host we are not.
        let enrolled = self.state.load_enrolled()?;
        if let Some(id) = enrolled.and_then(|enrolled| enrolled.host_id)
            && config.host_id != id
        {
            warn!(
                expected = %id,
                got = %config.host_id,
                "refusing a config for another host"
            );
            return Ok(CycleOutcome::Rejected);
        }
        if let Err(error) = config
            .check_supported_by(PROTOCOL_VERSION)
            .map(|_| ())
            .and_then(|()| config.validate())
        {
            warn!(%error, version = config.version, "refusing config");
            if !dry_run {
                self.report_rejection(last.as_ref(), Some(&config), error.to_string())
                    .await;
            }
            return Ok(CycleOutcome::Rejected);
        }
        if config.version < applied_version {
            info!(
                config = config.version,
                applied = applied_version,
                "ignoring a config older than the applied one"
            );
            return Ok(CycleOutcome::Stale);
        }
        if !dry_run
            && let Some(release) = &config.agent_release
            && let Err(error) = crate::update::apply(&self.panel, release).await
        {
            let detail = format!("agent update to {} failed: {error:#}", release.version);
            warn!(%detail, "keeping the current agent executable");
            self.report_rejection(last.as_ref(), Some(&config), detail)
                .await;
            return Ok(CycleOutcome::Rejected);
        }

        let mut plan = Vec::new();
        for section in sections(&config) {
            let wanted = render(&config, section)?;
            if self.dataplane.current(section, &config)?.as_deref() != Some(wanted.as_str()) {
                plan.push(PlannedChange { section });
            }
        }
        if dry_run {
            return Ok(CycleOutcome::DryRun(plan));
        }

        let mut changed = Vec::new();
        let mut messages = Vec::new();
        for (section, result) in apply_plan(
            &self.dataplane,
            &config,
            plan.iter().map(|change| change.section),
        ) {
            match result {
                Ok(()) => changed.push(section),
                Err(error) => {
                    warn!(section = section_name(section), %error, "config section failed to apply");
                    messages.push(ApplyMessage {
                        section,
                        severity: Severity::Error,
                        resource_id: None,
                        message: error.to_string(),
                    });
                }
            }
        }
        let outcome = if messages.is_empty() {
            self.state.save_last_config(&config)?;
            ApplyOutcome::Applied
        } else {
            ApplyOutcome::PartiallyApplied
        };
        info!(
            version = config.version,
            changed = changed.len(),
            ?outcome,
            "cycle applied"
        );

        let report = AgentReport {
            protocol_version: PROTOCOL_VERSION,
            host_id: config.host_id,
            agent_version: env!("CARGO_PKG_VERSION").to_owned(),
            applied_version: if outcome == ApplyOutcome::Applied {
                config.version
            } else {
                applied_version
            },
            outcome,
            refused_version: None,
            messages,
            keepalived: read_states(STATE_DIR.as_ref()),
            arp_probes: arp_probes(&self.host, &config),
            gateways: Vec::new(),
            applied_addon_snippets: self.dataplane.applied_addon_snippets(&config),
        };
        self.send(&report).await;
        Ok(CycleOutcome::Done { changed, outcome })
    }

    /// Reports a refusal. Without a known host id (nothing applied yet and an
    /// unreadable config) there is nobody to report as, so it only logs.
    async fn report_rejection(
        &self,
        last: Option<&DesiredHostConfig>,
        refused: Option<&DesiredHostConfig>,
        detail: String,
    ) {
        let Some(host_id) = refused.or(last).map(|config| config.host_id) else {
            return;
        };
        let report = AgentReport {
            protocol_version: PROTOCOL_VERSION,
            host_id,
            agent_version: env!("CARGO_PKG_VERSION").to_owned(),
            applied_version: last.map_or(0, |config| config.version),
            outcome: ApplyOutcome::Rejected,
            refused_version: refused.map(|config| config.version),
            messages: vec![ApplyMessage {
                section: ConfigSection::Protocol,
                severity: Severity::Error,
                resource_id: None,
                message: detail,
            }],
            keepalived: Vec::new(),
            // Nothing was applied, so nothing is probed: the refusal path
            // never reports ARP probe results.
            arp_probes: Vec::new(),
            gateways: Vec::new(),
            applied_addon_snippets: Vec::new(),
        };
        self.send(&report).await;
    }

    async fn send(&self, report: &AgentReport) {
        if let Err(error) = self.panel.send_report(report).await {
            warn!(%error, "could not report; the next cycle reports again");
        }
    }

    /// Repeats [`run_once`](Self::run_once) forever; a failed cycle is logged
    /// and the loop keeps running.
    pub async fn run_forever(&self, interval: Duration) {
        loop {
            if let Err(error) = self.run_once(false).await {
                warn!(%error, "cycle failed");
            }
            tokio::time::sleep(interval).await;
        }
    }
}

/// Prints a dry-run plan, one line per change.
pub fn print_plan(plan: &[PlannedChange]) {
    if plan.is_empty() {
        println!("nothing to change");
    }
    for change in plan {
        println!("would update {}", section_name(change.section));
    }
}

/// Probes every requested address once, in the config's order (IP-06).
///
/// Only completed outcomes reach the report: a reply is a conflict (carrying
/// the answering MAC when it parses), a quiet address is conflict-free. A
/// probe that errored is logged and left out, so the server never sees a
/// conflict-free answer for an address nobody answered; the next cycle probes
/// it again. The config's `interval_seconds` is the server's pacing, not a
/// timer the cycle runs.
fn arp_probes(host: &dyn Host, config: &DesiredHostConfig) -> Vec<ArpProbeResult> {
    config
        .arp_probes
        .iter()
        .filter_map(|target| {
            match probe_address(host, &target.interface, target.address) {
                ProbeOutcome::Error { kind } => {
                    warn!(
                        ip_id = %target.ip_id,
                        address = %target.address,
                        interface = %target.interface,
                        %kind,
                        "arp probe did not complete; the target stays out of the report"
                    );
                    None
                }
                // Completed probes always map: `into_report` only rejects the
                // `Error` variant handled above.
                outcome => outcome.into_report(target).ok(),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::fs;

    use nephos_proto::{AgentReport, ApplyOutcome, KeepalivedState, PROTOCOL_VERSION, VrrpState};

    use crate::keepalived::state::read_states;

    /// The report's keepalived field carries the states the `notify` files
    /// hold: the cycle fills it with `read_states` over the state dir, so the
    /// entries built from a temp state dir land in the report as they are.
    #[test]
    fn report_carries_the_states() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("vrrp-egress"), "MASTER").unwrap();

        let report = AgentReport {
            protocol_version: PROTOCOL_VERSION,
            host_id: "01936f8a-0000-7000-8000-000000000007".parse().unwrap(),
            agent_version: "0.0.0".to_owned(),
            applied_version: 1,
            outcome: ApplyOutcome::Applied,
            refused_version: None,
            messages: vec![],
            // The same fill the cycle uses in `run_once`.
            keepalived: read_states(dir.path()),
            arp_probes: vec![],
            gateways: vec![],
            applied_addon_snippets: vec![],
        };

        assert_eq!(
            report.keepalived,
            vec![KeepalivedState {
                instance: "vrrp-egress".to_owned(),
                state: VrrpState::Master,
                held_addresses: vec![],
            }]
        );
    }
}
