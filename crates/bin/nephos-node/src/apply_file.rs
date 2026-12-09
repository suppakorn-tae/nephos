//! `nephos-node apply-file`: one config file, applied once — the debug path
//! that needs no panel and no enrolment.

use std::path::Path;

use anyhow::{Context as _, bail};
use nephos_proto::{ConfigSection, DesiredHostConfig};

use crate::dataplane::{DataPlane, DataPlaneError, SECTIONS, render, section_name};

/// What one apply-file run did.
#[derive(Debug)]
pub struct ApplyFileOutcome {
    /// The sections whose text differed and applied cleanly, in [`SECTIONS`] order.
    pub changed: Vec<ConfigSection>,
    /// The sections that failed, with the error their apply returned.
    pub errors: Vec<(ConfigSection, DataPlaneError)>,
}

/// The `apply-file` subcommand: reads and validates the config, applies it as
/// one cycle and prints the changed sections. A file that cannot be read,
/// parsed or validated — and any section error — is an error the caller exits 1
/// on.
pub fn command(path: &Path, dataplane: &impl DataPlane) -> anyhow::Result<()> {
    let outcome = run(path, dataplane)?;
    for section in &outcome.changed {
        println!("applied {}", section_name(*section));
    }
    if outcome.changed.is_empty() && outcome.errors.is_empty() {
        println!("nothing to change");
    }
    for (section, error) in &outcome.errors {
        eprintln!("{}: {error}", section_name(*section));
    }
    if outcome.errors.is_empty() {
        Ok(())
    } else {
        bail!("{} section(s) failed to apply", outcome.errors.len())
    }
}

/// Reads `path` as a [`DesiredHostConfig`], validates it, then plans and applies
/// it through `dataplane` exactly as one cycle does: every section in
/// [`SECTIONS`] order is rendered, compared with `current`, and the sections
/// that differ are applied. No panel is contacted and no enrolment is needed.
pub fn run(path: &Path, dataplane: &impl DataPlane) -> anyhow::Result<ApplyFileOutcome> {
    let text = std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    let config: DesiredHostConfig =
        serde_json::from_str(&text).with_context(|| format!("parse {}", path.display()))?;
    config.validate()?;

    let mut plan = Vec::new();
    for section in SECTIONS {
        let wanted = render(&config, section)?;
        if dataplane.current(section)?.as_deref() != Some(wanted.as_str()) {
            plan.push(section);
        }
    }

    let mut changed = Vec::new();
    let mut errors = Vec::new();
    for section in plan {
        let result = render(&config, section).and_then(|wanted| dataplane.apply(section, &wanted));
        match result {
            Ok(()) => changed.push(section),
            Err(error) => errors.push((section, error)),
        }
    }
    Ok(ApplyFileOutcome { changed, errors })
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};

    use nephos_proto::{ConfigSection, ProtocolError};

    use super::run;
    use crate::dataplane::{DataPlane, DataPlaneError, FileDataPlane, SECTIONS, section_name};
    use crate::egress::plane::EgressPlane;
    use crate::egress::routes::RoutePlane;
    use crate::gateway::{GatewayError, GatewayPlane, Output, Pct};
    use crate::host::{FakeHost, Host, HostError};
    use crate::keepalived::KeepalivedPlane;

    /// A config with one entry in every section except `gateways`: applied once
    /// on a fresh state dir it must apply all five sections, in `SECTIONS` order.
    const CONFIG: &str = r#"{
        "protocol_version": {"major": 1, "minor": 0},
        "host_id": "01936f8a-0000-7000-8000-000000000007",
        "version": 1,
        "nat_rules": [{"type": "egress_snat",
            "vpc_id": "01936f8a-0000-7000-8000-000000000001",
            "subnet_id": "01936f8a-0000-7000-8000-000000000002",
            "subnet": "172.16.7.0", "vrf_id": 40,
            "source_address": "10.10.40.2", "egress_interface": "vmbr0.98"}],
        "vrf_routes": [{"vpc_id": "01936f8a-0000-7000-8000-000000000001",
            "vrf_id": 40, "default_via": "10.10.40.1",
            "source_address": "10.10.40.2", "egress_interface": "vmbr0.98",
            "mtu": 1450}],
        "keepalived_instances": [{"name": "LAB_VIP", "virtual_router_id": 51,
            "priority": 100, "interface": "vmbr0.40",
            "virtual_addresses": ["10.10.40.100"]}],
        "gateways": [],
        "arp_probes": [{"ip_id": "01936f8a-0000-7000-8000-000000000009",
            "address": "10.10.40.5", "interface": "vmbr0.40",
            "interval_seconds": 30}]}"#;

    /// The bottom of the plane chain: records the sections that reach it, then
    /// writes them through the real [`FileDataPlane`].
    struct Recording {
        applied: Mutex<Vec<ConfigSection>>,
        inner: FileDataPlane,
    }

    impl Recording {
        fn new(dir: PathBuf) -> Self {
            Self {
                applied: Mutex::new(Vec::new()),
                inner: FileDataPlane::new(dir),
            }
        }

        fn applied(&self) -> Vec<ConfigSection> {
            self.applied.lock().unwrap().clone()
        }
    }

    impl DataPlane for Arc<Recording> {
        fn current(&self, section: ConfigSection) -> Result<Option<String>, DataPlaneError> {
            self.inner.current(section)
        }
        fn apply(&self, section: ConfigSection, rendered: &str) -> Result<(), DataPlaneError> {
            self.applied.lock().unwrap().push(section);
            self.inner.apply(section, rendered)
        }
    }

    /// One fake host shared by every plane in the chain, so the test can assert
    /// the whole command sequence in order.
    #[derive(Clone)]
    struct SharedHost(Arc<FakeHost>);

    impl Host for SharedHost {
        fn run(
            &self,
            program: &str,
            args: &[&str],
            stdin: Option<&[u8]>,
        ) -> Result<Output, HostError> {
            self.0.run(program, args, stdin)
        }
    }

    /// A successful, empty host command response.
    fn ok() -> Result<Output, HostError> {
        Ok(Output {
            success: true,
            stdout: String::new(),
            stderr: String::new(),
        })
    }

    /// The response `sysctl -w net.ipv4.ip_forward=1` prints on success — the
    /// real format, `key = value` (#445).
    fn forwarding_on() -> Result<Output, HostError> {
        Ok(Output {
            success: true,
            stdout: "net.ipv4.ip_forward = 1\n".to_owned(),
            stderr: String::new(),
        })
    }

    /// The test config has no gateways, so no `pct` command may run.
    struct NoPct;

    impl Pct for NoPct {
        fn run(&self, _args: &[&str], _stdin: Option<&[u8]>) -> Result<Output, GatewayError> {
            unreachable!("the test config has no gateways")
        }
    }

    #[test]
    fn apply_file_applies_every_section_once() {
        let lab = tempfile::tempdir().unwrap();
        let rendered = lab.path().join("rendered");
        let recorder = Arc::new(Recording::new(rendered.clone()));
        // The commands the chain runs for CONFIG on a fresh state dir, in
        // order: the IPv4 forwarding prerequisite (the config has nat_rules),
        // nft check + load, the VRF route batch, the keepalived conf test +
        // reload. No gateways, so no `pct` command runs at all.
        let host = Arc::new(FakeHost::new([
            forwarding_on(),
            ok(),
            ok(),
            ok(),
            ok(),
            ok(),
        ]));

        let plane = GatewayPlane::with_host(
            EgressPlane::with_host(
                RoutePlane::with_host(
                    KeepalivedPlane::with_host(
                        Arc::clone(&recorder),
                        SharedHost(Arc::clone(&host)),
                        lab.path().join("keepalived.conf"),
                        lab.path().join("vrrp"),
                    ),
                    SharedHost(Arc::clone(&host)),
                ),
                SharedHost(Arc::clone(&host)),
            ),
            NoPct,
            SharedHost(Arc::clone(&host)),
            lab.path(),
        );

        let config = lab.path().join("config.json");
        std::fs::write(&config, CONFIG).unwrap();

        let outcome = run(&config, &plane).unwrap();
        assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
        // Every section applied exactly once, in the order SECTIONS names them.
        assert_eq!(outcome.changed, SECTIONS.to_vec());
        assert_eq!(recorder.applied(), SECTIONS.to_vec());
        // The planes ran their host commands, in order, through the fake.
        let calls = host.calls();
        assert_eq!(
            calls.iter().map(|c| c.program.as_str()).collect::<Vec<_>>(),
            ["sysctl", "nft", "nft", "ip", "keepalived", "systemctl"]
        );
        assert_eq!(calls[0].args, ["-w", "net.ipv4.ip_forward=1"]);
        assert_eq!(calls[1].args, ["-c", "-f", "-"]);
        assert_eq!(calls[3].args, ["-force", "-batch", "-"]);
        // And the innermost plane wrote every section's file.
        for section in SECTIONS {
            assert!(
                rendered
                    .join(format!("{}.json", section_name(section)))
                    .is_file()
            );
        }
    }

    #[test]
    fn apply_file_rejects_an_invalid_config() {
        let lab = tempfile::tempdir().unwrap();
        let rendered = lab.path().join("rendered");
        let recorder = Arc::new(Recording::new(rendered.clone()));

        // The same config with one MTU below MTU_MIN: validate must refuse the
        // whole config before any section is touched.
        let config = lab.path().join("config.json");
        std::fs::write(&config, CONFIG.replace("\"mtu\": 1450", "\"mtu\": 0")).unwrap();

        let error = run(&config, &recorder).unwrap_err();
        match error.downcast_ref::<ProtocolError>() {
            Some(ProtocolError::OutOfRange { field, .. }) => {
                assert_eq!(*field, "mtu", "the wrong field was refused: {error:?}")
            }
            _ => panic!("expected an out-of-range MTU refusal, got: {error:?}"),
        }
        // The refused config applied nothing: no section, no file.
        assert!(recorder.applied().is_empty());
        let written = std::fs::read_dir(&rendered)
            .map(|entries| entries.count())
            .unwrap_or(0);
        assert_eq!(written, 0, "the refused config wrote files");
    }
}
