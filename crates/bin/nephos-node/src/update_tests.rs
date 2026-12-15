//! Tests release verification, cycle failure reporting and loopback installation in a child process.

use std::fs;
use std::time::Duration;

use nephos_proto::{ApplyOutcome, ConfigSection, DesiredHostConfig};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::TcpListener;
use tokio::process::Command;

use super::*;
use crate::cycle::{Agent, CycleOutcome};
use crate::dataplane::FileDataPlane;
use crate::host::FakeHost;
use crate::panel::{CONFIG_PATH, HttpPanel};
use crate::state::StateDir;
use crate::tests::{FakePanel, config_json};

// These are the same signed bytes exercised by the panel's release checker.
const BINARY: &[u8] = b"Nephos agent fixture\n";
const SIGNATURE: &str =
    include_str!("../../../platform/nephos-engine/src/release_check/fixtures/agent.minisig");
const TEST_KEY: &str =
    include_str!("../../../platform/nephos-engine/src/release_check/fixtures/test.pub");
const VERSION: &str = "1.2.3";
const RUNNING_VERSION: &str = "0.9.0";
const CHILD_PANEL: &str = "NEPHOS_TEST_UPDATE_PANEL";
const RETURNED: &str = "update returned to the running agent";

fn release() -> AgentRelease {
    AgentRelease {
        version: VERSION.to_owned(),
        sha256: hex::encode(Sha256::digest(BINARY)),
        minisig: SIGNATURE.to_owned(),
    }
}

fn config(release: &AgentRelease) -> Vec<u8> {
    let mut config: DesiredHostConfig = serde_json::from_slice(&config_json(1, false)).unwrap();
    config.agent_release = Some(release.clone());
    serde_json::to_vec(&config).unwrap()
}

#[test]
fn signature_binds_the_bytes_key_and_version() {
    let mut release = release();
    verify(&release, BINARY, TEST_KEY).unwrap();
    assert!(verify(&release, BINARY, RELEASE_KEY).is_err());

    release.version = "1.2.4".to_owned();
    assert!(
        verify(&release, BINARY, TEST_KEY)
            .unwrap_err()
            .to_string()
            .contains("different release")
    );
}

#[test]
fn replaced_path_cannot_be_overwritten_by_an_agent_on_the_old_inode() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("agent");
    fs::write(&target, b"old agent").unwrap();
    let running = File::open(&target).unwrap();
    install(&target, &running, BINARY).unwrap();
    assert!(install(&target, &running, b"another release").is_err());
    assert_eq!(fs::read(&target).unwrap(), BINARY);
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[tokio::test]
async fn cycle_reports_update_failure_without_applying_config() {
    let dir = tempfile::tempdir().unwrap();
    let state = StateDir::new(dir.path());
    let mut release = release();
    let mut next = Version::parse(env!("CARGO_PKG_VERSION")).unwrap();
    next.major += 1;
    release.version = next.to_string();
    let agent = Agent {
        panel: FakePanel::serving(Some(config(&release))),
        dataplane: FileDataPlane::new(state.rendered_dir()),
        host: FakeHost::new([]),
        state,
    };

    assert!(matches!(
        agent.run_once(true).await.unwrap(),
        CycleOutcome::DryRun(_)
    ));
    assert!(agent.panel.reports.lock().unwrap().is_empty());
    assert_eq!(agent.run_once(false).await.unwrap(), CycleOutcome::Rejected);
    assert!(!agent.state.rendered_dir().exists());
    assert!(agent.state.load_last_config().unwrap().is_none());
    let reports = agent.panel.reports.lock().unwrap();
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].outcome, ApplyOutcome::Rejected);
    assert_eq!(reports[0].messages[0].section, ConfigSection::Protocol);
    assert!(
        reports[0].messages[0]
            .message
            .contains("release download failed")
    );
}

#[tokio::test]
#[ignore = "helper run by the loopback update test"]
async fn update_child() {
    let origin = std::env::var(CHILD_PANEL).expect("run from the loopback update test");
    let panel = HttpPanel::plain(&origin);
    let config: DesiredHostConfig =
        serde_json::from_slice(&panel.fetch_config().await.unwrap()).unwrap();
    let result = apply_release(
        &panel,
        &config.agent_release.unwrap(),
        &Version::parse(RUNNING_VERSION).unwrap(),
        TEST_KEY,
    )
    .await;
    println!("{RETURNED}: {result:?}");
}

struct Download<'a> {
    status: &'a str,
    digest: &'a str,
    body: &'a [u8],
}

impl<'a> Download<'a> {
    fn binary(digest: &'a str, body: &'a [u8]) -> Self {
        Self {
            status: "200 OK",
            digest,
            body,
        }
    }
}

async fn respond(listener: &TcpListener, path: &str, status: &str, headers: &str, body: &[u8]) {
    let (stream, _) = listener.accept().await.unwrap();
    let mut stream = BufReader::new(stream);
    let mut line = String::new();
    stream.read_line(&mut line).await.unwrap();
    assert_eq!(line, format!("GET {path} HTTP/1.1\r\n"));
    while line != "\r\n" {
        line.clear();
        assert_ne!(stream.read_line(&mut line).await.unwrap(), 0);
    }
    let mut response = format!(
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\n{headers}Connection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    response.extend_from_slice(body);
    stream.get_mut().write_all(&response).await.unwrap();
}

async fn launch(
    executable: &Path,
    release: &AgentRelease,
    download: Option<Download<'_>>,
) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut command = Command::new(executable);
    command
        .args([
            "--exact",
            "update::tests::update_child",
            "--ignored",
            "--nocapture",
        ])
        .env(
            CHILD_PANEL,
            format!("http://{}", listener.local_addr().unwrap()),
        )
        .kill_on_drop(true);
    let server = async {
        respond(&listener, CONFIG_PATH, "200 OK", "", &config(release)).await;
        if let Some(download) = download {
            let path = format!("/api/agent/v1/releases/{}", release.version);
            let headers = format!("X-Agent-SHA256: {}\r\n", download.digest);
            respond(&listener, &path, download.status, &headers, download.body).await;
        }
    };
    let (output, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(command.output(), server)
    })
    .await
    .unwrap();
    let output = output.unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}

#[tokio::test]
async fn loopback_releases_only_replace_and_exit_after_verification() {
    let dir = tempfile::tempdir().unwrap();
    let executable = dir.path().join("nephos-node");
    fs::copy(std::env::current_exe().unwrap(), &executable).unwrap();
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o750)).unwrap();
    let original = executable.metadata().unwrap();
    let signed = release();
    let mut bad_signature = release();
    let altered = b"different executable";
    bad_signature.sha256 = hex::encode(Sha256::digest(altered));

    let missing = Download {
        status: "404 Not Found",
        digest: &signed.sha256,
        body: b"",
    };
    for (release, download, reason) in [
        (
            &signed,
            Download::binary(&signed.sha256, altered),
            "SHA-256 mismatch",
        ),
        (
            &bad_signature,
            Download::binary(&bad_signature.sha256, altered),
            "verify agent minisign signature",
        ),
        (&signed, missing, "panel answered 404"),
        (&signed, Download::binary("wrong", BINARY), "X-Agent-SHA256"),
    ] {
        let output = launch(&executable, release, Some(download)).await;
        assert!(
            output.contains(RETURNED) && output.contains(reason),
            "{output}"
        );
        assert_eq!(executable.metadata().unwrap().ino(), original.ino());
    }
    for version in [RUNNING_VERSION, "0.9.0+another-build", "0.8.0"] {
        let release = AgentRelease {
            version: version.to_owned(),
            ..release()
        };
        let output = launch(&executable, &release, None).await;
        assert!(output.contains(&format!("{RETURNED}: Ok(())")), "{output}");
        assert_eq!(executable.metadata().unwrap().ino(), original.ino());
    }

    let download = Download::binary(&signed.sha256, BINARY);
    let output = launch(&executable, &signed, Some(download)).await;
    assert!(!output.contains(RETURNED), "{output}");
    assert_eq!(fs::read(&executable).unwrap(), BINARY);
    assert_ne!(executable.metadata().unwrap().ino(), original.ino());
    assert_eq!(
        executable.metadata().unwrap().permissions().mode() & 0o777,
        0o750
    );
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
}
