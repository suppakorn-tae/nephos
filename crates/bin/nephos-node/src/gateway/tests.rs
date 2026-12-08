//! Gateway apply tests against a fake `pct` (no container is touched).

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

use nephos_proto::{ApplyOutcome, ConfigSection, Severity};

use super::*;
use crate::cycle::{Agent, CycleOutcome};
use crate::dataplane::FileDataPlane;
use crate::state::StateDir;
use crate::tests::{FakePanel, HOST};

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
            || call.contains("systemctl is-active")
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
                "sh" => {
                    self.files.lock().unwrap().insert(
                        vmid,
                        stdin
                            .map(|s| String::from_utf8(s.to_vec()).unwrap())
                            .unwrap(),
                    );
                    ok("")
                }
                "systemctl" if args[4] == "is-active" => {
                    if self.active.lock().unwrap().contains(&vmid) {
                        ok("")
                    } else {
                        fail("")
                    }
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
            _ => fail("unexpected"),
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
    let g = gateway();
    assert!(apply_gateway(&pct, &g).unwrap());
    let after_first = pct.mutating().len();
    assert!(!apply_gateway(&pct, &g).unwrap());
    assert_eq!(pct.mutating().len(), after_first);
    assert!(in_place(&pct, &g).unwrap());
}

#[test]
fn a_changed_reservation_rewrites_once() {
    let pct = FakePct::with_managed(&[10_500]);
    let mut g = gateway();
    apply_gateway(&pct, &g).unwrap();
    g.reservations[0].hostname = "api".to_owned();
    assert!(apply_gateway(&pct, &g).unwrap());
    assert!(!apply_gateway(&pct, &g).unwrap());
}

#[test]
fn a_vmid_below_the_floor_is_refused_without_any_exec() {
    let pct = FakePct::with_managed(&[100]);
    let g = gateway_with(100, "app.internal");
    assert!(matches!(
        apply_gateway(&pct, &g),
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
    let g = gateway();
    assert!(matches!(
        apply_gateway(&pct, &g),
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
    *pct.fail_restarts.lock().unwrap() = 1;
    let g = gateway();
    assert!(apply_gateway(&pct, &g).is_err());
    assert!(!in_place(&pct, &g).unwrap());
    assert!(apply_gateway(&pct, &g).unwrap());
    assert_eq!(pct.restarts(), 2);
    assert!(!apply_gateway(&pct, &g).unwrap());
    assert_eq!(pct.restarts(), 2);
}

#[test]
fn the_write_argv_is_fixed_and_the_config_text_only_travels_on_stdin() {
    let pct = FakePct::with_managed(&[10_500]);
    apply_gateway(&pct, &gateway()).unwrap();
    let calls = pct.calls.lock().unwrap();
    let writes: Vec<_> = calls.iter().filter(|(c, _)| c.contains(" sh ")).collect();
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
    let rendered = serde_json::to_string_pretty(&vec![gateway()]).unwrap();
    let s = ConfigSection::Gateways;

    assert_eq!(plane.current(s).unwrap(), None);
    plane.apply(s, &rendered).unwrap();
    assert_eq!(
        plane.current(s).unwrap().as_deref(),
        Some(rendered.as_str())
    );
    let writes = plane.pct.mutating().len();
    plane.apply(s, &rendered).unwrap();
    assert_eq!(plane.pct.mutating().len(), writes);

    // The container is rebuilt empty: the stored config brings it back.
    plane.pct.files.lock().unwrap().clear();
    plane.pct.active.lock().unwrap().clear();
    assert_eq!(plane.current(s).unwrap(), None);
    plane.apply(s, &rendered).unwrap();
    assert_eq!(
        plane.current(s).unwrap().as_deref(),
        Some(rendered.as_str())
    );
}

#[test]
fn zero_reservations_is_dns_only_and_stable() {
    let dir = tempfile::tempdir().unwrap();
    let plane = plane(FakePct::with_managed(&[10_500]), &dir);
    let mut g = gateway();
    g.reservations.clear();
    let rendered = serde_json::to_string_pretty(&vec![g]).unwrap();
    plane.apply(ConfigSection::Gateways, &rendered).unwrap();
    let text = plane.pct.files.lock().unwrap()[&10_500].clone();
    assert!(text.contains("domain=app.internal") && !text.contains("dhcp-range"));
    let writes = plane.pct.mutating().len();
    plane.apply(ConfigSection::Gateways, &rendered).unwrap();
    assert_eq!(plane.pct.mutating().len(), writes);
}

#[test]
fn dry_run_through_the_plane_makes_no_mutating_call() {
    let dir = tempfile::tempdir().unwrap();
    let plane = plane(FakePct::with_managed(&[10_500]), &dir);
    let rendered = serde_json::to_string_pretty(&vec![gateway()]).unwrap();
    plane.apply(ConfigSection::NatRules, "[]").unwrap();
    plane
        .inner
        .apply(ConfigSection::Gateways, &rendered)
        .unwrap(); // stored, container empty
    let before = plane.pct.mutating().len();
    assert_eq!(plane.current(ConfigSection::Gateways).unwrap(), None);
    assert_eq!(plane.pct.mutating().len(), before);
}

#[test]
fn other_sections_never_reach_pct() {
    let dir = tempfile::tempdir().unwrap();
    let plane = plane(FakePct::default(), &dir);
    plane.apply(ConfigSection::NatRules, "[]").unwrap();
    assert!(plane.pct.calls.lock().unwrap().is_empty());
}

#[test]
fn a_missing_container_is_reported_and_the_others_are_still_configured() {
    let dir = tempfile::tempdir().unwrap();
    let pct = FakePct::with_managed(&[10_500, 10_501]);
    pct.missing.lock().unwrap().insert(10_500);
    let plane = plane(pct, &dir);
    let rendered =
        serde_json::to_string_pretty(&vec![gateway(), gateway_with(10_501, "b.internal")]).unwrap();
    let error = plane.apply(ConfigSection::Gateways, &rendered).unwrap_err();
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
    assert!(apply_gateway(&pct, &gateway()).is_err());
    let calls = pct.0.calls.lock().unwrap();
    assert!(
        calls
            .iter()
            .any(|(c, _)| c.ends_with("rm -f /etc/dnsmasq.d/.nephos.conf.tmp"))
    );
}
