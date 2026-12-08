//! Gateway apply tests against a fake `pct` (no container is touched).

use std::collections::HashMap;
use std::sync::Mutex;

use nephos_proto::ConfigSection;

use super::*;
use crate::dataplane::FileDataPlane;

#[derive(Default)]
struct FakePct {
    files: Mutex<HashMap<u32, String>>,
    calls: Mutex<Vec<(u32, String)>>,
}

impl FakePct {
    fn mutating_calls(&self) -> usize {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, c)| c != "cat")
            .count()
    }
}

impl Pct for FakePct {
    fn exec(
        &self,
        vmid: u32,
        argv: &[&str],
        stdin: Option<&[u8]>,
    ) -> Result<Option<String>, GatewayError> {
        self.calls.lock().unwrap().push((vmid, argv[0].to_owned()));
        match argv[0] {
            "cat" => Ok(self.files.lock().unwrap().get(&vmid).cloned()),
            "sh" => {
                let text = String::from_utf8(stdin.unwrap().to_vec()).unwrap();
                self.files.lock().unwrap().insert(vmid, text);
                Ok(Some(String::new()))
            }
            _ => Ok(Some(String::new())),
        }
    }
}

fn gateway() -> GatewayConfig {
    let json = r#"{"gateway_id":"01936f8a-0000-7000-8000-000000000005",
      "vpc_id":"01936f8a-0000-7000-8000-000000000003","ct_vmid":10500,
      "dns_domain":"app.internal","dhcp_mtu":1450,
      "reservations":[{"vm_id":"01936f8a-0000-7000-8000-000000000008",
      "mac_address":"aa:bb:cc:dd:ee:01","address":"10.10.40.11","hostname":"web"}]}"#;
    serde_json::from_str(json).unwrap()
}

#[test]
fn applying_twice_is_a_no_op() {
    let pct = FakePct::default();
    let g = gateway();
    assert!(apply_gateway(&pct, &g).unwrap());
    let after_first = pct.mutating_calls();
    assert_eq!(after_first, 2); // write + restart
    assert!(!apply_gateway(&pct, &g).unwrap());
    assert_eq!(pct.mutating_calls(), after_first);
    assert!(in_place(&pct, &g).unwrap());
}

#[test]
fn a_changed_reservation_rewrites_once() {
    let pct = FakePct::default();
    let mut g = gateway();
    apply_gateway(&pct, &g).unwrap();
    g.reservations[0].hostname = "api".to_owned();
    assert!(apply_gateway(&pct, &g).unwrap());
    assert!(!apply_gateway(&pct, &g).unwrap());
}

#[test]
fn plane_applies_then_reports_nothing_to_do_and_heals_a_rebuilt_container() {
    let dir = tempfile::tempdir().unwrap();
    let plane = GatewayPlane::new(
        FileDataPlane::new(dir.path().to_owned()),
        FakePct::default(),
    );
    let rendered = serde_json::to_string_pretty(&vec![gateway()]).unwrap();
    let s = ConfigSection::Gateways;

    assert_eq!(plane.current(s).unwrap(), None);
    plane.apply(s, &rendered).unwrap();
    assert_eq!(
        plane.current(s).unwrap().as_deref(),
        Some(rendered.as_str())
    );
    let writes = plane.pct.mutating_calls();
    plane.apply(s, &rendered).unwrap();
    assert_eq!(plane.pct.mutating_calls(), writes);

    // The container is rebuilt empty: the stored config brings it back.
    plane.pct.files.lock().unwrap().clear();
    assert_eq!(plane.current(s).unwrap(), None);
    plane.apply(s, &rendered).unwrap();
    assert_eq!(
        plane.current(s).unwrap().as_deref(),
        Some(rendered.as_str())
    );
}

#[test]
fn other_sections_never_reach_pct() {
    let dir = tempfile::tempdir().unwrap();
    let plane = GatewayPlane::new(
        FileDataPlane::new(dir.path().to_owned()),
        FakePct::default(),
    );
    plane.apply(ConfigSection::NatRules, "[]").unwrap();
    assert!(plane.pct.calls.lock().unwrap().is_empty());
}
