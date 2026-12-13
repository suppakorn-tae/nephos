//! `nephos-node apply-file`: one config file, applied once — the debug path
//! that needs no panel and no enrolment.

use std::path::Path;

use anyhow::{Context as _, bail};
use nephos_proto::{ConfigSection, DesiredHostConfig};

use crate::dataplane::{DataPlane, DataPlaneError, SECTIONS, apply_plan, render, section_name};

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
    config.check_supported_by(nephos_proto::PROTOCOL_VERSION)?;
    config.validate()?;

    let mut plan = Vec::new();
    for section in SECTIONS {
        let wanted = render(&config, section)?;
        if dataplane.current(section, &config)?.as_deref() != Some(wanted.as_str()) {
            plan.push(section);
        }
    }

    let mut changed = Vec::new();
    let mut errors = Vec::new();
    for (section, result) in apply_plan(dataplane, &config, plan) {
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

    use nephos_proto::{ConfigSection, DesiredHostConfig, ProtocolError};

    use super::run;
    use crate::dataplane::{DataPlane, DataPlaneError, FileDataPlane, SECTIONS, section_name};
    use crate::egress::plane::EgressPlane;
    use crate::egress::routes::RoutePlane;
    use crate::gateway::{GatewayError, GatewayPlane, Output, Pct};
    use crate::host::{FakeHost, Host, HostError};
    use crate::keepalived::KeepalivedPlane;

    /// A config with one entry in every section except `gateways`: applied once
    /// on a fresh state dir it must apply all sections, in `SECTIONS` order.
    const CONFIG: &str = r#"{
        "protocol_version": {"major": 1, "minor": 0},
        "host_id": "01936f8a-0000-7000-8000-000000000007",
        "version": 1,
        "nat_rules": [{"type": "egress_snat",
            "vpc_id": "01936f8a-0000-7000-8000-000000000001",
            "subnet_id": "01936f8a-0000-7000-8000-000000000002",
            "subnet": "172.16.7.0", "vrf_device": "vrf_test", "vrf_id": 40,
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
        fn current(
            &self,
            section: ConfigSection,
            config: &DesiredHostConfig,
        ) -> Result<Option<String>, DataPlaneError> {
            self.inner.current(section, config)
        }
        fn apply(
            &self,
            section: ConfigSection,
            rendered: &str,
            config: &DesiredHostConfig,
        ) -> Result<(), DataPlaneError> {
            self.applied.lock().unwrap().push(section);
            self.inner.apply(section, rendered, config)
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
            match (program, args) {
                (
                    "ip",
                    ["-4", "-j", "-d", "-N", "rule", "show"]
                    | ["-4", "-j", "-d", "-N", "route", "show", "table", "all"]
                    | ["-j", "-d", "link", "show", "type", "vrf"]
                    | ["-4", "-j", "addr", "show"],
                ) => Ok(Output {
                    stdout: "[]".to_owned(),
                    ..ok()?
                }),
                _ => self.0.run(program, args, stdin),
            }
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
        // nft check + load, the keepalived policy inventory, script-user
        // check, conf test and reload (#484). The route plane installs
        // nothing (#486), and the config has no gateways. The last two
        // responses are the second run's read-only
        // checks: the nephos table still exists, and the VRF table holds only
        // the SDN's BGP steering default — which the route plane must not
        // delete or even plan a change over.
        let host = Arc::new(FakeHost::new([
            forwarding_on(),
            ok(),
            ok(),
            // `getent passwd keepalived_script` finds no user on a fresh
            // host, so the plane creates it before `--config-test`.
            Err(HostError::Failed {
                program: "getent".to_owned(),
                code: 2,
                stderr: String::new(),
            }),
            ok(),
            ok(),
            ok(),
            // `nft list table inet nephos`: the table is in place.
            ok(),
            // `ip route show table 40 default`: only the BGP steering default.
            Ok(Output {
                success: true,
                stdout: "default via 10.10.40.1 dev vmbr0.98 proto bgp metric 20 onlink\n"
                    .to_owned(),
                stderr: String::new(),
            }),
        ]));

        let plane = GatewayPlane::with_host(
            EgressPlane::with_host(
                RoutePlane::with_host(
                    KeepalivedPlane::with_host(
                        Arc::clone(&recorder),
                        SharedHost(Arc::clone(&host)),
                        lab.path().join("keepalived.conf"),
                        lab.path().join("vrrp"),
                        lab.path().join("sbin"),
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
            [
                "sysctl",
                "nft",
                "nft",
                "getent",
                "useradd",
                "keepalived",
                "systemctl"
            ],
            "the route plane installs no default route any more (#486)"
        );
        assert_eq!(calls[0].args, ["-w", "net.ipv4.ip_forward=1"]);
        assert_eq!(calls[1].args, ["-c", "-f", "-"]);
        assert_eq!(
            calls[1].stdin, calls[2].stdin,
            "nft check and load read the same ruleset"
        );
        assert_eq!(
            calls[3..5]
                .iter()
                .map(|c| (c.program.as_str(), c.args.clone()))
                .collect::<Vec<_>>(),
            [
                (
                    "getent",
                    vec!["passwd".to_owned(), "keepalived_script".to_owned()]
                ),
                (
                    "useradd",
                    vec![
                        "--system".to_owned(),
                        "--no-create-home".to_owned(),
                        "keepalived_script".to_owned()
                    ]
                ),
            ],
            "the keepalived_script user must be ensured before the conf test (#484)"
        );
        // And the innermost plane wrote every section's file.
        for section in SECTIONS {
            assert!(
                rendered
                    .join(format!("{}.json", section_name(section)))
                    .is_file()
            );
        }

        // The idempotency contract (#484): a second run plans nothing — every
        // section is in place, the script user already exists — so it changes
        // nothing and `apply-file` prints exactly `nothing to change`. The
        // only host commands it runs are the read-only existence checks the
        // egress and route planes make in `current`; no keepalived or user
        // command runs again.
        let calls_after_first = host.calls().len();
        let again = run(&config, &plane).unwrap();
        assert!(again.errors.is_empty(), "{:?}", again.errors);
        assert!(
            again.changed.is_empty(),
            "the second run changed {:?}",
            again.changed
        );
        let second_run = &host.calls()[calls_after_first..];
        assert!(
            second_run
                .iter()
                .all(|call| matches!(call.program.as_str(), "nft" | "ip")),
            "the second run ran only read-only checks, got {:?}",
            second_run.iter().map(|c| &c.program).collect::<Vec<_>>()
        );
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
