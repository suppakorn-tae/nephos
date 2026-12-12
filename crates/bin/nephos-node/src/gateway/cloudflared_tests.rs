//! Fixture tests for verified, idempotent cloudflared installation.

use super::*;
use crate::gateway::Output;
use crate::host::HostError;
use std::sync::Mutex;

const FIXTURE: &[u8] = b"fixture package\n";
const HASH: &str = "b92ea39694ec23e6c61bd75144feb311ae31c13606f75e958485ab56fc496ceb";

#[derive(Default)]
struct FakePct {
    installed: Mutex<bool>,
    calls: Mutex<Vec<String>>,
}
impl Pct for FakePct {
    fn run(&self, args: &[&str], _: Option<&[u8]>) -> Result<Output, GatewayError> {
        self.calls.lock().unwrap().push(args.join(" "));
        let query = args.contains(&"dpkg-query");
        if args.contains(&"dpkg") {
            *self.installed.lock().unwrap() = true;
        }
        let present = *self.installed.lock().unwrap();
        Ok(Output {
            success: !query || present,
            stdout: if query && present {
                format!("install ok installed {VERSION}")
            } else {
                String::new()
            },
            stderr: String::new(),
        })
    }
}
#[derive(Default)]
struct FakeHost {
    calls: Mutex<usize>,
}
impl Host for FakeHost {
    fn run(&self, program: &str, args: &[&str], _: Option<&[u8]>) -> Result<Output, HostError> {
        assert_eq!(program, "curl");
        *self.calls.lock().unwrap() += 1;
        let output = args.iter().position(|a| *a == "--output").unwrap();
        std::fs::write(args[output + 1], FIXTURE).unwrap();
        Ok(Output {
            success: true,
            ..Output::default()
        })
    }
}

#[test]
fn verified_package_installs_once_and_second_run_is_noop() {
    let dir = tempfile::tempdir().unwrap();
    let pct = FakePct::default();
    let host = FakeHost::default();
    assert!(ensure_with(&pct, &host, 10500, dir.path(), HASH).unwrap());
    assert!(!ensure_with(&pct, &host, 10500, dir.path(), HASH).unwrap());
    assert_eq!(*host.calls.lock().unwrap(), 1);
    let calls = pct.calls.lock().unwrap();
    assert_eq!(calls.iter().filter(|c| c.starts_with("push ")).count(), 1);
    assert_eq!(calls.iter().filter(|c| c.contains("dpkg -i")).count(), 1);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[test]
fn mismatch_refuses_before_push_or_install_and_cleans_download() {
    let dir = tempfile::tempdir().unwrap();
    let pct = FakePct::default();
    let host = FakeHost::default();
    let err = ensure_with(&pct, &host, 10500, dir.path(), "bad hash").unwrap_err();
    assert!(err.to_string().contains("checksum mismatch"));
    assert!(
        pct.calls
            .lock()
            .unwrap()
            .iter()
            .all(|c| !c.starts_with("push ") && !c.contains("dpkg -i"))
    );
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}
