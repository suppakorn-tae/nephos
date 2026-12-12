//! Exercise the gateway join script against a local filesystem and fake Tailscale.

use std::{
    io::Write,
    os::unix::fs::PermissionsExt,
    process::{Command, Stdio},
};

use super::*;
use crate::gateway::Output;

const KEY: &str = "fixture-gateway-key";
const HOSTNAME: &str = "nephos-example";

struct Gateway(tempfile::TempDir);

impl Gateway {
    fn new() -> Self {
        let fixture = Self(tempfile::tempdir().unwrap());
        std::fs::create_dir(fixture.path("etc")).unwrap();
        std::fs::write(fixture.path("forwarding"), "0").unwrap();
        fixture.install_script(
            "sysctl",
            r#"
if [ "$1" = -w ]; then printf 1 > "$FIXTURE/forwarding"; fi
cat "$FIXTURE/forwarding"
"#,
        );
        fixture.install_script("tailscale", r#"
set -eu
printf '%s\n' "$*" >> "$FIXTURE/calls"
case "$1" in
    status)
        if [ -e "$FIXTURE/joined" ]; then
            printf '{"BackendState":"Running","TUN":true,"Self":{"ID":"n-gateway","HostName":"nephos-example","Tags":["tag:nephos"]}}'
        else
            printf '{"BackendState":"NeedsLogin","TUN":true,"Self":null}'
        fi ;;
    up)
        test "$2" = --auth-key
        key=${3#file:}
        test "$(stat -c %a "$key")" = 600
        test "$(cat "$key")" = fixture-gateway-key
        if test -e "$FIXTURE/fail"; then cat "$key" >&2; exit 1; fi
        touch "$FIXTURE/joined"
        printf '%s' "${5#--advertise-routes=}" > "$FIXTURE/routes" ;;
    set) printf '%s' "${2#--advertise-routes=}" > "$FIXTURE/routes" ;;
    debug)
        routes=$(cat "$FIXTURE/routes")
        if [ -z "$routes" ]; then printf '{"AdvertiseRoutes":null}'; else
            printf '{"AdvertiseRoutes":["%s"]}' "$(printf '%s' "$routes" | sed 's/,/","/g')"
        fi ;;
esac
"#);
        fixture
    }

    fn path(&self, path: &str) -> std::path::PathBuf {
        self.0.path().join(path)
    }

    fn install_script(&self, name: &str, script: &str) {
        let path = self.path(name);
        std::fs::write(&path, format!("#!/bin/sh\n{script}")).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn read(&self, path: &str) -> String {
        std::fs::read_to_string(self.path(path)).unwrap()
    }
}

impl Pct for Gateway {
    fn run(&self, args: &[&str], stdin: Option<&[u8]>) -> Result<Output, GatewayError> {
        assert_eq!(&args[..3], &["exec", "10500", "--"]);
        assert!(args.iter().all(|arg| !arg.contains(KEY)));
        let path = format!(
            "{}:{}",
            self.0.path().display(),
            std::env::var("PATH").unwrap()
        );
        let mut argv: Vec<_> = args[3..].iter().map(ToString::to_string).collect();
        if argv[0] == "sh" {
            argv[2] = format!(
                r#"
stat() {{
    result=$(command stat "$@") || return
    case "$result" in "$(id -u)":*) printf '0:%s\n' "${{result#*:}}" ;; *) printf '%s\n' "$result" ;; esac
}}
{}"#,
                argv[2].replace("/etc/", &format!("{}/etc/", self.0.path().display()))
            );
        }
        let mut child = Command::new(&argv[0])
            .args(&argv[1..])
            .env("PATH", path)
            .env("FIXTURE", self.0.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        if let Some(bytes) = stdin {
            child.stdin.take().unwrap().write_all(bytes).unwrap();
        }
        let output = child.wait_with_output().unwrap();
        Ok(Output {
            success: output.status.success(),
            stdout: String::from_utf8(output.stdout).unwrap(),
            stderr: String::from_utf8(output.stderr).unwrap(),
        })
    }
}

fn config() -> TailscaleConfig {
    TailscaleConfig {
        hostname: HOSTNAME.into(),
        tag: "tag:nephos".into(),
        device_id: None,
        routes: vec!["10.10.40.0/24".into(), "10.10.41.0/24".into()],
        auth_key: Some(TailscaleAuthKey::new(KEY.into())),
    }
}

#[test]
fn join_removes_private_key_and_route_changes_keep_the_device() {
    let gateway = Gateway::new();
    let mut config = config();
    assert!(apply(&gateway, 10500, Some(&config)).unwrap());
    assert_eq!(gateway.read("routes"), "10.10.40.0/24,10.10.41.0/24");
    assert!(!gateway.path("etc/nephos/.tailscale-key").exists());
    assert!(in_place(&gateway, 10500, Some(&config)).unwrap());
    assert!(!apply(&gateway, 10500, Some(&config)).unwrap());

    config.device_id = Some("n-gateway".into());
    config.auth_key = None;
    config.routes = vec!["10.10.42.0/24".into()];
    assert!(apply(&gateway, 10500, Some(&config)).unwrap());
    assert_eq!(gateway.read("routes"), "10.10.42.0/24");
    config.routes.clear();
    assert!(apply(&gateway, 10500, Some(&config)).unwrap());
    assert_eq!(gateway.read("routes"), "");
    assert!(in_place(&gateway, 10500, Some(&config)).unwrap());

    let calls = gateway.read("calls");
    assert_eq!(
        calls.lines().filter(|line| line.starts_with("up ")).count(),
        1
    );
    assert!(!calls.contains(KEY));
}

#[test]
fn failed_join_discards_key_and_command_output() {
    let gateway = Gateway::new();
    std::fs::write(gateway.path("fail"), "").unwrap();
    let error = apply(&gateway, 10500, Some(&config())).unwrap_err();
    assert!(error.to_string().contains("join Tailscale"));
    assert!(
        gateway
            .read("calls")
            .lines()
            .any(|line| line.starts_with("up "))
    );
    assert!(!format!("{error} {error:?}").contains(KEY));
    assert!(!gateway.path("etc/nephos/.tailscale-key").exists());
}

#[test]
fn a_rebuilt_gateway_cannot_enroll_over_the_recorded_device() {
    let gateway = Gateway::new();
    let mut config = config();
    config.device_id = Some("n-existing".into());
    assert!(apply(&gateway, 10500, Some(&config)).is_err());
    assert!(!gateway.read("calls").contains("up "));
}
