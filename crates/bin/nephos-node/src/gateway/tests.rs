//! Gateway apply tests against a fake `pct` (no container is touched).

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Mutex;

use nephos_proto::{ApplyOutcome, ConfigSection, Severity};

use super::*;
use crate::cycle::{Agent, CycleOutcome};
use crate::dataplane::{FileDataPlane, testutil::empty_config};
use crate::host::{FakeHost, Host, HostCall, HostError};
use crate::state::StateDir;
use crate::tests::{FakePanel, HOST, silent_host};

const WRITE_SCRIPT: &str = "cat > /etc/dnsmasq.d/.nephos.conf.tmp";

#[derive(Default)]
struct FakePct {
    /// Containers carrying the `nephos-managed` tag.
    managed: Mutex<HashSet<u32>>,
    /// Containers that do not exist.
    missing: Mutex<HashSet<u32>>,
    files: Mutex<HashMap<u32, String>>,
    active: Mutex<HashSet<u32>>,
    fail_restarts: Mutex<u32>,
    /// Containers whose dnsmasq is missing; every other container has it installed.
    no_dnsmasq: Mutex<HashSet<u32>>,
    /// How many more `dpkg -i` calls fail before one succeeds.
    fail_dpkg: Mutex<u32>,
    /// Every `pct` call: the joined args and the stdin text.
    calls: Mutex<Vec<(String, Option<String>)>>,
}

impl FakePct {
    fn with_managed(vmids: &[u32]) -> Self {
        let fake = Self::default();
        fake.managed.lock().unwrap().extend(vmids);
        fake
    }
    fn is_read_only(call: &str) -> bool {
        call.starts_with("config ")
            || call.contains(" -- cat /etc/")
            || call.contains(" -- dpkg-query")
            || call.contains("systemctl is-active")
            || call.contains("nephos-cloudflared.service")
    }
    fn mutating(&self) -> Vec<(String, Option<String>)> {
        let calls = self.calls.lock().unwrap();
        calls
            .iter()
            .filter(|(c, _)| !Self::is_read_only(c))
            .cloned()
            .collect()
    }
    fn restarts(&self) -> usize {
        self.mutating()
            .iter()
            .filter(|(c, _)| c.ends_with("systemctl restart dnsmasq"))
            .count()
    }
}

impl Pct for FakePct {
    fn run(&self, args: &[&str], stdin: Option<&[u8]>) -> Result<Output, GatewayError> {
        let line = args.join(" ");
        self.calls.lock().unwrap().push((
            line.clone(),
            stdin.map(|s| String::from_utf8(s.to_vec()).unwrap()),
        ));
        let ok = |stdout: &str| {
            Ok(Output {
                success: true,
                stdout: stdout.to_owned(),
                stderr: String::new(),
            })
        };
        let fail = |stderr: &str| {
            Ok(Output {
                success: false,
                stdout: String::new(),
                stderr: stderr.to_owned(),
            })
        };
        let vmid: u32 = args[1].parse().unwrap();
        match args[0] {
            "config" => {
                if self.missing.lock().unwrap().contains(&vmid) {
                    return fail("no such container");
                }
                let tags = if self.managed.lock().unwrap().contains(&vmid) {
                    "tags: other;nephos-managed\n"
                } else {
                    "tags: nephos-managed-not\n"
                };
                ok(&format!("hostname: gw\n{tags}"))
            }
            "exec" => match args[3] {
                "cat" => match self.files.lock().unwrap().get(&vmid) {
                    Some(text) => ok(text),
                    None => fail("no such file"),
                },
                "sh" if args[5].contains("nephos-cloudflared.service") => ok(""),
                "sh" => {
                    self.files.lock().unwrap().insert(
                        vmid,
                        stdin
                            .map(|s| String::from_utf8(s.to_vec()).unwrap())
                            .unwrap(),
                    );
                    ok("")
                }
                "dpkg-query" if args.last() == Some(&"cloudflared") => {
                    ok("install ok installed 2025.11.1\n")
                }
                "dpkg-query" => {
                    if self.no_dnsmasq.lock().unwrap().contains(&vmid) {
                        fail(
                            "dpkg-query: package 'dnsmasq' is not installed and no information is available",
                        )
                    } else {
                        ok("install ok installed\n")
                    }
                }
                "dpkg" => {
                    let mut left = self.fail_dpkg.lock().unwrap();
                    if *left > 0 {
                        *left -= 1;
                        return fail("dpkg: dnsmasq: dependency problems");
                    }
                    drop(left);
                    self.no_dnsmasq.lock().unwrap().remove(&vmid);
                    ok("")
                }
                "systemctl" if args[4] == "is-active" => {
                    if self.active.lock().unwrap().contains(&vmid) {
                        ok("")
                    } else {
                        fail("")
                    }
                }
                "systemctl" if args[4] == "enable" => {
                    self.active.lock().unwrap().insert(vmid);
                    ok("")
                }
                "systemctl" => {
                    let mut left = self.fail_restarts.lock().unwrap();
                    if *left > 0 {
                        *left -= 1;
                        return fail("restart failed");
                    }
                    self.active.lock().unwrap().insert(vmid);
                    ok("")
                }
                _ => ok(""),
            },
            "push" => ok(""),
            _ => fail("unexpected"),
        }
    }
}

/// A fake host for the install path: `lxc-info` answers with a fixed PID and
/// `apt-get` "downloads" a fake .deb into the archives directory it was given.
/// Every call is recorded, so tests can check the exact arguments.
#[derive(Default)]
struct FakeDownloader {
    calls: Mutex<Vec<HostCall>>,
}

impl Host for FakeDownloader {
    fn run(&self, program: &str, args: &[&str], stdin: Option<&[u8]>) -> Result<Output, HostError> {
        self.calls.lock().unwrap().push(HostCall {
            program: program.to_owned(),
            args: args.iter().map(|arg| (*arg).to_owned()).collect(),
            stdin: stdin.map(<[u8]>::to_vec),
        });
        let ok = |stdout: &str| {
            Ok(Output {
                success: true,
                stdout: stdout.to_owned(),
                stderr: String::new(),
            })
        };
        match program {
            "lxc-info" => ok("4321\n"),
            "apt-get" => {
                let dir = args
                    .iter()
                    .find_map(|arg| arg.strip_prefix("Dir::Cache::archives="))
                    .expect("apt-get without an archives directory");
                std::fs::write(
                    Path::new(dir).join("dnsmasq_2.90-1_all.deb"),
                    b"fake package\n",
                )
                .unwrap();
                ok("Get:1 dnsmasq\n")
            }
            other => Err(HostError::Failed {
                program: other.to_owned(),
                code: 1,
                stderr: "unexpected host command".to_owned(),
            }),
        }
    }
}

fn gateway_with(vmid: u32, domain: &str) -> GatewayConfig {
    let json = format!(
        r#"{{"gateway_id":"01936f8a-0000-7000-8000-000000000005",
      "vpc_id":"01936f8a-0000-7000-8000-000000000003","ct_vmid":{vmid},
      "dns_domain":"{domain}","dhcp_mtu":1450,
      "reservations":[{{"vm_id":"01936f8a-0000-7000-8000-000000000008",
      "mac_address":"aa:bb:cc:dd:ee:01","address":"10.10.40.11","hostname":"web"}}]}}"#
    );
    serde_json::from_str(&json).unwrap()
}

fn gateway() -> GatewayConfig {
    gateway_with(10_500, "app.internal")
}

fn plane(pct: FakePct, dir: &tempfile::TempDir) -> GatewayPlane<FileDataPlane, FakePct> {
    GatewayPlane::new(FileDataPlane::new(dir.path().to_owned()), pct)
}

#[test]
fn applying_twice_is_a_no_op() {
    let pct = FakePct::with_managed(&[10_500]);
    let host = FakeHost::new([]); // dnsmasq is installed: no host command may run
    let state = tempfile::tempdir().unwrap();
    let g = gateway();
    assert!(apply_gateway(&pct, &host, &g, state.path()).unwrap());
    let after_first = pct.mutating().len();
    assert!(!apply_gateway(&pct, &host, &g, state.path()).unwrap());
    assert_eq!(pct.mutating().len(), after_first);
    assert!(in_place(&pct, &g).unwrap());
}

#[test]
fn a_changed_reservation_rewrites_once() {
    let pct = FakePct::with_managed(&[10_500]);
    let host = FakeHost::new([]);
    let state = tempfile::tempdir().unwrap();
    let mut g = gateway();
    apply_gateway(&pct, &host, &g, state.path()).unwrap();
    g.reservations[0].hostname = "api".to_owned();
    assert!(apply_gateway(&pct, &host, &g, state.path()).unwrap());
    assert!(!apply_gateway(&pct, &host, &g, state.path()).unwrap());
}

#[test]
fn a_vmid_below_the_floor_is_refused_without_any_exec() {
    let pct = FakePct::with_managed(&[100]);
    let host = FakeHost::new([]);
    let state = tempfile::tempdir().unwrap();
    let g = gateway_with(100, "app.internal");
    assert!(matches!(
        apply_gateway(&pct, &host, &g, state.path()),
        Err(GatewayError::Refused { .. })
    ));
    assert!(matches!(
        in_place(&pct, &g),
        Err(GatewayError::Refused { .. })
    ));
    assert!(pct.calls.lock().unwrap().is_empty());
}

#[test]
fn an_untagged_container_is_refused_before_any_exec() {
    let pct = FakePct::default(); // 10500 exists but is not tagged
    let host = FakeHost::new([]);
    let state = tempfile::tempdir().unwrap();
    let g = gateway();
    assert!(matches!(
        apply_gateway(&pct, &host, &g, state.path()),
        Err(GatewayError::Refused { .. })
    ));
    assert!(matches!(
        in_place(&pct, &g),
        Err(GatewayError::Refused { .. })
    ));
    assert!(
        pct.calls
            .lock()
            .unwrap()
            .iter()
            .all(|(c, _)| c.starts_with("config "))
    );
}

#[test]
fn a_failed_restart_is_retried_on_the_next_apply() {
    let pct = FakePct::with_managed(&[10_500]);
    let host = FakeHost::new([]);
    let state = tempfile::tempdir().unwrap();
    *pct.fail_restarts.lock().unwrap() = 1;
    let g = gateway();
    assert!(apply_gateway(&pct, &host, &g, state.path()).is_err());
    assert!(!in_place(&pct, &g).unwrap());
    assert!(apply_gateway(&pct, &host, &g, state.path()).unwrap());
    assert_eq!(pct.restarts(), 2);
    assert!(!apply_gateway(&pct, &host, &g, state.path()).unwrap());
    assert_eq!(pct.restarts(), 2);
}

#[test]
fn the_write_argv_is_fixed_and_the_config_text_only_travels_on_stdin() {
    let pct = FakePct::with_managed(&[10_500]);
    let host = FakeHost::new([]);
    let state = tempfile::tempdir().unwrap();
    apply_gateway(&pct, &host, &gateway(), state.path()).unwrap();
    let calls = pct.calls.lock().unwrap();
    let writes: Vec<_> = calls
        .iter()
        .filter(|(c, _)| c.contains(WRITE_SCRIPT))
        .collect();
    assert_eq!(writes.len(), 1);
    assert_eq!(writes[0].0, format!("exec 10500 -- sh -c {WRITE_SCRIPT}"));
    let text = writes[0].1.as_deref().unwrap();
    assert!(text.contains("host-record=web.app.internal"));
    assert!(
        calls
            .iter()
            .filter(|(c, _)| c.contains("web.app.internal"))
            .count()
            == 0
    );
    // The config is checked before it is moved into place.
    let order: Vec<_> = calls.iter().map(|(c, _)| c.as_str()).collect();
    let test = order
        .iter()
        .position(|c| c.contains("dnsmasq --test"))
        .unwrap();
    let mv = order.iter().position(|c| c.contains(" mv ")).unwrap();
    assert!(test < mv);
}

#[test]
fn plane_applies_then_reports_nothing_to_do_and_heals_a_rebuilt_container() {
    let dir = tempfile::tempdir().unwrap();
    let plane = plane(FakePct::with_managed(&[10_500]), &dir);
    let config = empty_config();
    let rendered = serde_json::to_string_pretty(&vec![gateway()]).unwrap();
    let s = ConfigSection::Gateways;

    assert_eq!(plane.current(s, &config).unwrap(), None);
    plane.apply(s, &rendered, &config).unwrap();
    assert_eq!(
        plane.current(s, &config).unwrap().as_deref(),
        Some(rendered.as_str())
    );
    let writes = plane.pct.mutating().len();
    plane.apply(s, &rendered, &config).unwrap();
    assert_eq!(plane.pct.mutating().len(), writes);

    // The container is rebuilt empty: the stored config brings it back.
    plane.pct.files.lock().unwrap().clear();
    plane.pct.active.lock().unwrap().clear();
    assert_eq!(plane.current(s, &config).unwrap(), None);
    plane.apply(s, &rendered, &config).unwrap();
    assert_eq!(
        plane.current(s, &config).unwrap().as_deref(),
        Some(rendered.as_str())
    );
}

#[test]
fn zero_reservations_is_dns_only_and_stable() {
    let dir = tempfile::tempdir().unwrap();
    let plane = plane(FakePct::with_managed(&[10_500]), &dir);
    let config = empty_config();
    let mut g = gateway();
    g.reservations.clear();
    let rendered = serde_json::to_string_pretty(&vec![g]).unwrap();
    plane
        .apply(ConfigSection::Gateways, &rendered, &config)
        .unwrap();
    let text = plane.pct.files.lock().unwrap()[&10_500].clone();
    assert!(text.contains("domain=app.internal") && !text.contains("dhcp-range"));
    let writes = plane.pct.mutating().len();
    plane
        .apply(ConfigSection::Gateways, &rendered, &config)
        .unwrap();
    assert_eq!(plane.pct.mutating().len(), writes);
}

#[test]
fn dry_run_through_the_plane_makes_no_mutating_call() {
    let dir = tempfile::tempdir().unwrap();
    let plane = plane(FakePct::with_managed(&[10_500]), &dir);
    let config = empty_config();
    let rendered = serde_json::to_string_pretty(&vec![gateway()]).unwrap();
    plane.apply(ConfigSection::NatRules, "[]", &config).unwrap();
    plane
        .inner
        .apply(ConfigSection::Gateways, &rendered, &config)
        .unwrap(); // stored, container empty
    let before = plane.pct.mutating().len();
    assert_eq!(
        plane.current(ConfigSection::Gateways, &config).unwrap(),
        None
    );
    assert_eq!(plane.pct.mutating().len(), before);
}

#[test]
fn other_sections_never_reach_pct() {
    let dir = tempfile::tempdir().unwrap();
    let plane = plane(FakePct::default(), &dir);
    let config = empty_config();
    plane.apply(ConfigSection::NatRules, "[]", &config).unwrap();
    assert!(plane.pct.calls.lock().unwrap().is_empty());
}

#[test]
fn a_missing_container_is_reported_and_the_others_are_still_configured() {
    let dir = tempfile::tempdir().unwrap();
    let pct = FakePct::with_managed(&[10_500, 10_501]);
    pct.missing.lock().unwrap().insert(10_500);
    let plane = plane(pct, &dir);
    let config = empty_config();
    let rendered =
        serde_json::to_string_pretty(&vec![gateway(), gateway_with(10_501, "b.internal")]).unwrap();
    let error = plane
        .apply(ConfigSection::Gateways, &rendered, &config)
        .unwrap_err();
    assert!(error.to_string().contains("10500"), "{error}");
    assert!(plane.pct.files.lock().unwrap().contains_key(&10_501));
}

fn host_config(gateways: &str) -> Vec<u8> {
    format!(
        r#"{{"protocol_version":{{"major":1,"minor":0}},"host_id":"{HOST}","version":1,
        "nat_rules":[],"vrf_routes":[],"keepalived_instances":[],"gateways":{gateways},
        "arp_probes":[{{"ip_id":"01936f8a-0000-7000-8000-000000000009","address":"10.10.40.5","interface":"vmbr0","interval_seconds":30}}]}}"#
    )
    .into_bytes()
}

#[tokio::test]
async fn one_bad_gateway_does_not_stop_the_cycle_or_the_report() {
    let dir = tempfile::tempdir().unwrap();
    let good = serde_json::to_string(&gateway()).unwrap();
    let bad = serde_json::to_string(&gateway_with(10_501, "bad domain")).unwrap();
    let agent = Agent {
        panel: FakePanel::serving(Some(host_config(&format!("[{bad},{good}]")))),
        dataplane: GatewayPlane::new(
            FileDataPlane::new(dir.path().join("rendered")),
            FakePct::with_managed(&[10_500, 10_501]),
        ),
        host: silent_host(),
        state: StateDir::new(dir.path().to_owned()),
    };
    std::fs::create_dir_all(dir.path().join("rendered")).unwrap();

    // Dry-run still plans every section.
    let CycleOutcome::DryRun(plan) = agent.run_once(true).await.unwrap() else {
        panic!("expected a dry-run plan");
    };
    assert!(plan.iter().any(|c| c.section == ConfigSection::ArpProbes));
    assert!(plan.iter().any(|c| c.section == ConfigSection::Gateways));

    let CycleOutcome::Done { changed, outcome } = agent.run_once(false).await.unwrap() else {
        panic!("expected a done cycle");
    };
    assert_eq!(outcome, ApplyOutcome::PartiallyApplied);
    assert!(changed.contains(&ConfigSection::ArpProbes));
    assert!(!changed.contains(&ConfigSection::Gateways));
    // The valid gateway was configured even though the other failed.
    assert!(
        agent
            .dataplane
            .pct
            .files
            .lock()
            .unwrap()
            .contains_key(&10_500)
    );
    let reports = agent.panel.reports.lock().unwrap();
    let message = &reports[0].messages[0];
    assert_eq!(message.section, ConfigSection::Gateways);
    assert_eq!(message.severity, Severity::Error);
}

#[test]
fn a_failed_move_removes_the_temp_file() {
    struct FailMv(FakePct);
    impl Pct for FailMv {
        fn run(&self, args: &[&str], stdin: Option<&[u8]>) -> Result<Output, GatewayError> {
            if args.get(3) == Some(&"mv") {
                self.0.calls.lock().unwrap().push((args.join(" "), None));
                return Ok(Output::default());
            }
            self.0.run(args, stdin)
        }
    }
    let pct = FailMv(FakePct::with_managed(&[10_500]));
    let host = FakeHost::new([]);
    let state = tempfile::tempdir().unwrap();
    assert!(apply_gateway(&pct, &host, &gateway(), state.path()).is_err());
    let calls = pct.0.calls.lock().unwrap();
    assert!(
        calls
            .iter()
            .any(|(c, _)| c.ends_with("rm -f /etc/dnsmasq.d/.nephos.conf.tmp"))
    );
}

#[test]
fn installed_dnsmasq_skips_the_download() {
    let state = tempfile::tempdir().unwrap();
    // dnsmasq is installed (the fake's default), so no host command may run at all.
    let host = FakeHost::new([]);
    let pct = FakePct::with_managed(&[10_500]);
    let installed = super::install::ensure_dnsmasq(&pct, &host, 10_500, state.path()).unwrap();
    assert!(!installed);
    assert!(host.calls().is_empty());
    let calls = pct.calls.lock().unwrap();
    assert!(calls.iter().any(|(c, _)| c.contains("dpkg-query")));
    assert!(
        !calls
            .iter()
            .any(|(c, _)| c.contains("push ") || c.contains("dpkg -i"))
    );
}

#[test]
fn missing_dnsmasq_downloads_with_the_container_status_file_and_installs() {
    let state = tempfile::tempdir().unwrap();
    let pkgs = state.path().join("pkgs-10500");
    let pct = FakePct::with_managed(&[10_500]);
    pct.no_dnsmasq.lock().unwrap().insert(10_500);
    let host = FakeDownloader::default();

    let installed = super::install::ensure_dnsmasq(&pct, &host, 10_500, state.path()).unwrap();
    assert!(installed);

    // The host first read the container's init PID, then downloaded with the
    // container's own dpkg status into a per-vmid directory under the state root.
    let calls = host.calls.lock().unwrap();
    let lxc = &calls[0];
    assert_eq!(lxc.program, "lxc-info");
    assert_eq!(lxc.args, ["-n", "10500", "-p", "-H"]);
    let apt = calls
        .iter()
        .find(|call| call.program == "apt-get")
        .expect("no apt-get call");
    let archives = format!("Dir::Cache::archives={}", pkgs.display());
    assert!(apt.args.iter().any(|a| a == "--download-only"));
    assert!(apt.args.iter().any(|a| a == "dnsmasq"));
    assert!(
        apt.args
            .iter()
            .any(|a| { a == "Dir::State::status=/proc/4321/root/var/lib/dpkg/status" })
    );
    assert!(apt.args.iter().any(|a| a == &archives));
    drop(calls);

    // The package was pushed in, installed, removed from the container's /tmp, and
    // dnsmasq enabled. The host download directory is gone again.
    let pct_calls = pct.calls.lock().unwrap();
    let text: Vec<&str> = pct_calls.iter().map(|(c, _)| c.as_str()).collect();
    let deb = format!("{}/dnsmasq_2.90-1_all.deb", pkgs.display());
    assert!(
        text.contains(&format!("push 10500 {deb} /tmp/dnsmasq_2.90-1_all.deb").as_str()),
        "{text:?}"
    );
    assert!(text.contains(&"exec 10500 -- dpkg -i /tmp/dnsmasq_2.90-1_all.deb"));
    assert!(text.contains(&"exec 10500 -- rm -f /tmp/dnsmasq_2.90-1_all.deb"));
    assert!(text.contains(&"exec 10500 -- systemctl enable --now dnsmasq"));
    drop(pct_calls);
    assert!(!pkgs.exists());
    assert!(pct.active.lock().unwrap().contains(&10_500));
}

#[test]
fn a_failed_dpkg_is_reported_and_retried_next_cycle() {
    let state = tempfile::tempdir().unwrap();
    let pct = FakePct::with_managed(&[10_500]);
    pct.no_dnsmasq.lock().unwrap().insert(10_500);
    *pct.fail_dpkg.lock().unwrap() = 1;
    let host = FakeDownloader::default();

    // The first install fails at `dpkg -i`; the error names the failing command.
    let error = super::install::ensure_dnsmasq(&pct, &host, 10_500, state.path()).unwrap_err();
    assert!(error.to_string().contains("dpkg -i"), "{error}");
    // dnsmasq is still missing, so the package was not marked installed.
    assert!(pct.no_dnsmasq.lock().unwrap().contains(&10_500));

    // The next cycle downloads and installs again, and this time succeeds.
    assert!(super::install::ensure_dnsmasq(&pct, &host, 10_500, state.path()).unwrap());
    assert!(!pct.no_dnsmasq.lock().unwrap().contains(&10_500));
    // A third call sees dnsmasq installed and does nothing.
    assert!(!super::install::ensure_dnsmasq(&pct, &host, 10_500, state.path()).unwrap());
}

#[test]
fn the_guard_runs_before_any_install() {
    let state = tempfile::tempdir().unwrap();
    let host = FakeHost::new([]); // any host command would panic: none may run

    // An untagged container is refused by the guard before any exec or host command.
    let pct = FakePct::default(); // 10500 exists but is not tagged
    let error = apply_gateway(&pct, &host, &gateway(), state.path()).unwrap_err();
    assert!(matches!(error, GatewayError::Refused { .. }));
    assert!(host.calls().is_empty());
    assert!(
        pct.calls
            .lock()
            .unwrap()
            .iter()
            .all(|(c, _)| c.starts_with("config ")),
        "only the guard's config read may run"
    );

    // A vmid below the floor is refused before any pct or host command at all.
    let below = FakePct::with_managed(&[100]);
    assert!(matches!(
        apply_gateway(
            &below,
            &host,
            &gateway_with(100, "app.internal"),
            state.path()
        ),
        Err(GatewayError::Refused { .. })
    ));
    assert!(below.calls.lock().unwrap().is_empty());
    assert!(host.calls().is_empty());

    // The same holds through the data plane: the guard still precedes any install.
    let dir = tempfile::tempdir().unwrap();
    let plane = GatewayPlane::with_host(
        FileDataPlane::new(dir.path().to_owned()),
        FakePct::default(),
        FakeHost::new([]),
        state.path(),
    );
    let rendered = serde_json::to_string(&vec![gateway()]).unwrap();
    assert!(
        plane
            .apply(ConfigSection::Gateways, &rendered, &empty_config())
            .is_err()
    );
}

#[test]
fn tailscale_key_requires_the_gateway_tag_before_any_exec() {
    let pct = FakePct::with_managed(&[10_500]);
    let host = FakeHost::new([]);
    let state = tempfile::tempdir().unwrap();
    let mut gateway = gateway();
    gateway.tailscale = Some(nephos_proto::TailscaleConfig {
        hostname: "nephos-example".into(),
        tag: "tag:nephos".into(),
        routes: vec![],
        device_id: None,
        auth_key: Some(nephos_proto::TailscaleAuthKey::new("fixture-key".into())),
    });
    assert!(matches!(
        apply_gateway(&pct, &host, &gateway, state.path()),
        Err(GatewayError::Refused { .. })
    ));
    let calls = pct.calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0], ("config 10500".into(), None));
}
