//! Exercise tunnel reconciliation against a local filesystem and fake systemd.

use std::io::Write;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::process::{Command, Stdio};

use super::*;
use crate::gateway::Output;
use nephos_proto::{TunnelConfig, TunnelToken};

struct Fixture {
    dir: tempfile::TempDir,
}
impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("etc/systemd/system")).unwrap();
        let systemctl = dir.path().join("systemctl");
        std::fs::write(
            &systemctl,
            r#"#!/bin/sh
printf '%s\n' "$*" >> "$FIXTURE/calls"
case "$1" in
 is-active) test -e "$FIXTURE/active" ;;
 is-enabled) test -e "$FIXTURE/enabled" ;;
 stop) rm -f "$FIXTURE/active" ;;
 start) touch "$FIXTURE/active" ;;
 enable) touch "$FIXTURE/enabled" ;;
 disable) rm -f "$FIXTURE/enabled" ;;
 daemon-reload) : ;;
esac
"#,
        )
        .unwrap();
        std::fs::set_permissions(systemctl, std::fs::Permissions::from_mode(0o755)).unwrap();
        Self { dir }
    }
    fn path(&self, path: &str) -> std::path::PathBuf {
        self.dir.path().join(path)
    }
    fn calls(&self) -> String {
        std::fs::read_to_string(self.path("calls")).unwrap_or_default()
    }
}
impl Pct for Fixture {
    fn run(&self, args: &[&str], stdin: Option<&[u8]>) -> Result<Output, GatewayError> {
        assert_eq!(&args[..5], &["exec", "10500", "--", "sh", "-c"]);
        assert!(!args.iter().any(|arg| arg.contains("fixture-secret")));
        let script = args[5].replace("/etc/", &format!("{}/etc/", self.dir.path().display()));
        let path = format!(
            "{}:{}",
            self.dir.path().display(),
            std::env::var("PATH").unwrap()
        );
        // The fixture runs unprivileged. Map its own UID to container root while
        // retaining the real stat call and mode check.
        let script = format!(
            r#"stat() {{
    result=$(command stat "$@") || return
    uid=$(id -u)
    case "$result" in
        "$uid":*) printf '0:%s\n' "${{result#*:}}" ;;
        *) printf '%s\n' "$result" ;;
    esac
}}
{script}"#
        );
        let mut child = Command::new("sh")
            .args(["-c", &script])
            .env("PATH", path)
            .env("FIXTURE", self.dir.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        if let Some(data) = stdin {
            let _ = child.stdin.take().unwrap().write_all(data);
        }
        let output = child.wait_with_output().unwrap();
        Ok(Output {
            success: output.status.success(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }
}
fn token(value: &str) -> TunnelConfig {
    TunnelConfig {
        token: TunnelToken::new(value.into()),
    }
}

#[test]
fn service_tracks_token_and_removal() {
    let f = Fixture::new();
    let first = token("fixture-secret-one");
    let second = token("fixture-secret-two");
    let stale = f.path("stale-token");
    std::fs::write(&stale, "old contents").unwrap();
    std::fs::create_dir(f.path("etc/nephos")).unwrap();
    std::fs::hard_link(&stale, f.path("etc/nephos/.cloudflared-token.tmp")).unwrap();
    assert!(apply(&f, 10500, Some(&first)).unwrap());
    assert_eq!(std::fs::read_to_string(&stale).unwrap(), "old contents");
    let path = f.path("etc/nephos/cloudflared-token");
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "fixture-secret-one"
    );
    assert_eq!(std::fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
    assert!(in_place(&f, 10500, Some(&first)).unwrap());
    assert!(!apply(&f, 10500, Some(&first)).unwrap());
    assert_eq!(
        f.calls()
            .lines()
            .filter(|s| s.starts_with("start "))
            .count(),
        1
    );
    assert!(apply(&f, 10500, Some(&second)).unwrap());
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "fixture-secret-two"
    );
    assert_eq!(
        f.calls()
            .lines()
            .filter(|s| s.starts_with("start "))
            .count(),
        2
    );
    assert!(apply(&f, 10500, None).unwrap());
    assert!(!path.exists());
    assert!(in_place(&f, 10500, None).unwrap());
    assert!(!apply(&f, 10500, None).unwrap());
    let calls = f.calls();
    assert!(calls.contains("stop nephos-cloudflared.service"));
    assert!(!calls.contains("fixture-secret"));
    let unit =
        std::fs::read_to_string(f.path("etc/systemd/system/nephos-cloudflared.service")).unwrap();
    assert!(unit.contains(&format!(
        "tunnel run --token-file {}/etc/nephos/cloudflared-token",
        f.dir.path().display()
    )));
    assert!(!unit.contains("fixture-secret"));
}
